//! Exact profile and aggregation oracle for newline-delimited JSON. It doesn't use CLP.
//!
//! Usage: `ndjson-oracle [--raw] [--threads N] [--queries FILE] [--groups DIRECTORY] [--profile FILE] < input`
//!
//! The input is a tar stream, or plain NDJSON with `--raw`. Results go to stdout as JSON.
//!
//! A query with `group`, a list of fields, also gets one result per group. They go to
//! `DIRECTORY/<id>.jsonl`, one line per group: `[[key, ...], rows, [count, sum], ...]`, with one
//! pair per field, ordered by the keys, NULL first. A key is NULL if the field is missing, null or
//! not a string.
mod expr;

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{Read, Write};
use std::sync::{mpsc, Arc, Mutex};

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Value};

use crate::expr::{Expr, Val};

const CHUNK_SIZE: usize = 4 << 20;
const MAX_DISTINCT: usize = 200;

#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(word))
                .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// Exact aggregates of one field, with integers and floating point numbers kept apart.
#[derive(Clone, Default)]
struct Agg {
    ints: u64,
    sum: i128,
    min: Option<i128>,
    max: Option<i128>,
    floats: u64,
    fsum: f64,
    fmin: Option<f64>,
    fmax: Option<f64>,
    non_numeric: u64,
}

impl Agg {
    fn add_int(&mut self, v: i128) {
        self.ints += 1;
        self.sum += v;
        self.min = Some(self.min.map_or(v, |m| m.min(v)));
        self.max = Some(self.max.map_or(v, |m| m.max(v)));
    }

    fn add_float(&mut self, v: f64) {
        self.floats += 1;
        self.fsum += v;
        self.fmin = Some(self.fmin.map_or(v, |m| m.min(v)));
        self.fmax = Some(self.fmax.map_or(v, |m| m.max(v)));
    }

    fn merge(&mut self, o: &Self) {
        self.ints += o.ints;
        self.sum += o.sum;
        self.min = [self.min, o.min].into_iter().flatten().min();
        self.max = [self.max, o.max].into_iter().flatten().max();
        self.floats += o.floats;
        self.fsum += o.fsum;
        self.fmin = [self.fmin, o.fmin].into_iter().flatten().reduce(f64::min);
        self.fmax = [self.fmax, o.fmax].into_iter().flatten().reduce(f64::max);
        self.non_numeric += o.non_numeric;
    }

    fn to_json(&self) -> Value {
        let mut out = json!({
            "count": self.ints,
            "sum": self.min.map(|_| int_json(self.sum)),
            "min": self.min.map(int_json),
            "max": self.max.map(int_json),
        });
        if self.ints > 0 {
            out["sum_fits_int64"] = json!(i64::try_from(self.sum).is_ok());
        }
        if self.floats > 0 {
            out["float"] = json!({"count": self.floats, "sum": self.fsum, "min": self.fmin, "max": self.fmax});
        }
        if self.non_numeric > 0 {
            out["non_numeric"] = json!(self.non_numeric);
        }
        out
    }
}

fn int_json(v: i128) -> Value {
    i64::try_from(v).map_or_else(|_| json!(v.to_string()), |v| json!(v))
}

#[derive(Default)]
struct PathStats {
    slot: Option<usize>,
    last_event: u64,
    events: u64,
    repeats: u64,
    nulls: u64,
    bools: u64,
    strings: u64,
    empty_strings: u64,
    objects: u64,
    arrays: u64,
    agg: Agg,
    bits: BTreeMap<i16, u64>,
    distinct_ints: FastMap<i128, u64>,
    many_ints: bool,
    distinct_strings: FastMap<String, u64>,
    many_strings: bool,
    float_examples: Vec<f64>,
}

impl PathStats {
    fn merge(&mut self, o: Self) {
        self.events += o.events;
        self.repeats += o.repeats;
        self.nulls += o.nulls;
        self.bools += o.bools;
        self.strings += o.strings;
        self.empty_strings += o.empty_strings;
        self.objects += o.objects;
        self.arrays += o.arrays;
        self.agg.merge(&o.agg);
        for (k, v) in o.bits {
            *self.bits.entry(k).or_default() += v;
        }
        for (k, v) in o.distinct_ints {
            *self.distinct_ints.entry(k).or_default() += v;
        }
        for (k, v) in o.distinct_strings {
            *self.distinct_strings.entry(k).or_default() += v;
        }
        self.many_ints |= o.many_ints || self.distinct_ints.len() > MAX_DISTINCT;
        self.many_strings |= o.many_strings || self.distinct_strings.len() > MAX_DISTINCT;
        self.float_examples.extend(o.float_examples);
        self.float_examples.truncate(5);
    }

    fn to_json(&self, events: u64) -> Value {
        let mut out = json!({
            "events": self.events,
            "share": self.events as f64 / events as f64,
            "types": {
                "int": self.agg.ints, "float": self.agg.floats, "string": self.strings,
                "bool": self.bools, "null": self.nulls, "object": self.objects,
                "array": self.arrays,
            },
            "repeats_in_event": self.repeats,
        });
        if self.agg.ints + self.agg.floats > 0 {
            out["numbers"] = self.agg.to_json();
            // Key: number of bits of the absolute value, negative for negative values.
            out["bit_lengths"] = json!(self
                .bits
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<BTreeMap<_, _>>());
            if !self.many_ints {
                let mut values: Vec<_> = self.distinct_ints.iter().collect();
                values.sort();
                out["distinct_ints"] =
                    json!(values.iter().map(|(k, v)| json!([int_json(**k), v])).collect::<Vec<_>>());
            }
            if !self.float_examples.is_empty() {
                out["float_examples"] = json!(self.float_examples);
            }
        }
        if self.strings > 0 {
            out["empty_strings"] = json!(self.empty_strings);
            if !self.many_strings {
                let mut values: Vec<_> = self.distinct_strings.iter().collect();
                values.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                out["distinct_strings"] = json!(values);
            }
        }
        out
    }
}

struct Column {
    slot: usize,
    is_time: bool,
}

struct Query {
    id: String,
    filter: Option<Expr>,
    columns: Vec<Column>,
    keys: Option<Vec<usize>>,
}

/// The parsed queries, and the fields that they read. A name that starts with `@` is the field's
/// timestamp in milliseconds since the epoch.
#[derive(Default)]
struct Plan {
    queries: Vec<Query>,
    fields: Vec<String>,
    specs: Vec<Value>,
}

impl Plan {
    fn load(path: &str) -> Self {
        let mut plan = Self::default();
        let text = std::fs::read_to_string(path).expect("queries file");
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let spec: Value = serde_json::from_str(line).expect("query line");
            let filter = spec["where"]
                .as_str()
                .map(|text| expr::parse(text, &mut |name| slot(&mut plan.fields, name)).expect(text));
            let columns = spec["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .map(|f| {
                    let name = f.as_str().expect("field name");
                    let path = name.trim_start_matches('@');
                    Column { slot: slot(&mut plan.fields, path), is_time: path != name }
                })
                .collect();
            let keys = spec["group"].as_array().map(|names| {
                names
                    .iter()
                    .map(|f| slot(&mut plan.fields, f.as_str().expect("key name")))
                    .collect()
            });
            let id = spec["id"].as_str().expect("id").to_owned();
            plan.queries.push(Query { id, filter, columns, keys });
            plan.specs.push(spec);
        }
        plan
    }
}

fn slot(fields: &mut Vec<String>, name: &str) -> usize {
    fields.iter().position(|f| f == name).unwrap_or_else(|| {
        fields.push(name.to_owned());
        fields.len() - 1
    })
}

#[derive(Clone, Default)]
struct Group {
    rows: u64,
    /// Number and sum of the integers of each field.
    sums: Vec<(u64, i128)>,
}

#[derive(Clone, Default)]
struct QueryResult {
    rows: u64,
    aggs: Vec<Agg>,
    groups: FastMap<Box<[u8]>, Group>,
    /// Values of key fields that aren't strings, NULL or missing.
    other_keys: u64,
}

impl QueryResult {
    fn new(query: &Query) -> Self {
        Self { aggs: vec![Agg::default(); query.columns.len()], ..Default::default() }
    }

    fn merge(&mut self, o: Self) {
        self.rows += o.rows;
        self.other_keys += o.other_keys;
        for (a, b) in self.aggs.iter_mut().zip(&o.aggs) {
            a.merge(b);
        }
        for (key, group) in o.groups {
            let all = self.groups.entry(key).or_default();
            all.rows += group.rows;
            all.sums.resize(group.sums.len(), (0, 0));
            for (a, b) in all.sums.iter_mut().zip(&group.sums) {
                a.0 += b.0;
                a.1 += b.1;
            }
        }
    }
}

/// Appends a key, so that different tuples of keys give different bytes.
fn encode_key(out: &mut Vec<u8>, key: Option<&str>) {
    match key {
        None => out.push(0),
        Some(text) => {
            out.push(1);
            out.extend_from_slice(&(text.len() as u32).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
    }
}

fn decode_keys(mut bytes: &[u8]) -> Vec<Option<&str>> {
    let mut keys = Vec::new();
    while let Some((tag, rest)) = bytes.split_first() {
        if *tag == 0 {
            keys.push(None);
            bytes = rest;
        } else {
            let (len, rest) = rest.split_at(4);
            let (text, rest) =
                rest.split_at(u32::from_le_bytes(len.try_into().expect("four bytes")) as usize);
            keys.push(Some(std::str::from_utf8(text).expect("UTF-8")));
            bytes = rest;
        }
    }
    keys
}

fn write_groups(path: &std::path::Path, result: &QueryResult) {
    let mut groups: Vec<_> = result.groups.iter().map(|(k, g)| (decode_keys(k), g)).collect();
    groups.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).expect("groups file"));
    for (keys, group) in groups {
        let mut line = vec![json!(keys), json!(group.rows)];
        line.extend(
            group.sums.iter().map(|(n, sum)| json!([n, (*n > 0).then(|| int_json(*sum))])),
        );
        writeln!(out, "{}", Value::from(line)).expect("groups file");
    }
    out.flush().expect("groups file");
}

#[derive(Clone, Default)]
struct FileStats {
    events: u64,
    begin: Option<i64>,
    end: Option<i64>,
}

struct Worker {
    plan: Arc<Plan>,
    profile: bool,
    path: String,
    index: FastMap<Box<str>, u32>,
    paths: Vec<PathStats>,
    event: u64,
    values: Vec<(u64, Val)>,
    key: Vec<u8>,
    results: Vec<QueryResult>,
    files: Vec<FileStats>,
    bad: u64,
    bad_examples: Vec<String>,
    no_time: u64,
    time_slot: usize,
}

impl Worker {
    fn new(plan: Arc<Plan>, profile: bool, time_slot: usize) -> Self {
        let results = plan.queries.iter().map(QueryResult::new).collect();
        let values = vec![(0, Val::Missing); plan.fields.len()];
        Self {
            plan,
            profile,
            path: String::new(),
            index: FastMap::default(),
            paths: Vec::new(),
            event: 0,
            values,
            key: Vec::new(),
            results,
            files: Vec::new(),
            bad: 0,
            bad_examples: Vec::new(),
            no_time: 0,
            time_slot,
        }
    }

    fn stats(&mut self) -> usize {
        if let Some(i) = self.index.get(self.path.as_str()) {
            return *i as usize;
        }
        let i = self.paths.len();
        self.index.insert(self.path.as_str().into(), i as u32);
        let slot = self.plan.fields.iter().position(|f| *f == self.path);
        self.paths.push(PathStats { slot, ..Default::default() });
        i
    }

    /// Counts the current path in the current event and hands its value to the queries.
    fn visit(&mut self, value: Val, update: impl FnOnce(&mut PathStats)) {
        let i = self.stats();
        let p = &mut self.paths[i];
        if let Some(slot) = p.slot {
            self.values[slot] = (self.event, value);
        }
        if self.profile {
            if p.last_event == self.event {
                p.repeats += 1;
            } else {
                p.last_event = self.event;
                p.events += 1;
            }
            update(p);
        }
    }

    fn visit_string(&mut self, s: &str) {
        let i = self.stats();
        let value = if self.paths[i].slot.is_some() { Val::Str(s.into()) } else { Val::Missing };
        self.visit(value, |p| {
            p.strings += 1;
            p.empty_strings += u64::from(s.is_empty());
            if !p.many_strings {
                if let Some(n) = p.distinct_strings.get_mut(s) {
                    *n += 1;
                } else {
                    p.distinct_strings.insert(s.to_owned(), 1);
                    p.many_strings = p.distinct_strings.len() > MAX_DISTINCT;
                }
            }
        });
    }

    fn visit_int(&mut self, v: i128) {
        self.visit(Val::Int(v), |p| {
            p.agg.add_int(v);
            let bits = 128 - v.unsigned_abs().leading_zeros() as i16;
            *p.bits.entry(if v < 0 { -bits } else { bits }).or_default() += 1;
            if !p.many_ints {
                *p.distinct_ints.entry(v).or_default() += 1;
                p.many_ints = p.distinct_ints.len() > MAX_DISTINCT;
            }
        });
    }

    fn chunk(&mut self, file: usize, data: &[u8]) {
        if self.files.len() <= file {
            self.files.resize(file + 1, FileStats::default());
        }
        for line in data.split(|b| *b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            self.event += 1;
            self.path.clear();
            let mut de = serde_json::Deserializer::from_slice(line);
            let parsed = Walk(self).deserialize(&mut de).and_then(|()| de.end());
            if let Err(e) = parsed {
                self.bad += 1;
                if self.bad_examples.len() < 5 {
                    let text = String::from_utf8_lossy(&line[..line.len().min(300)]).into_owned();
                    self.bad_examples.push(format!("file {file}: {e}: {text}"));
                }
                continue;
            }
            self.finish_event(file);
        }
    }

    fn finish_event(&mut self, file: usize) {
        for v in &mut self.values {
            if v.0 != self.event {
                *v = (self.event, Val::Missing);
            }
        }
        let f = &mut self.files[file];
        f.events += 1;
        match self.values[self.time_slot].1.epoch_ms() {
            Some(t) => {
                f.begin = Some(f.begin.map_or(t, |b| b.min(t)));
                f.end = Some(f.end.map_or(t, |e| e.max(t)));
            }
            None => self.no_time += 1,
        }
        let plan = self.plan.clone();
        for (q, r) in plan.queries.iter().zip(&mut self.results) {
            if let Some(filter) = &q.filter {
                if filter.eval(&self.values) != Some(true) {
                    continue;
                }
            }
            r.rows += 1;
            if let Some(keys) = &q.keys {
                self.key.clear();
                for slot in keys {
                    let text = match &self.values[*slot].1 {
                        Val::Str(text) => Some(&**text),
                        Val::Missing | Val::Null => None,
                        _ => {
                            r.other_keys += 1;
                            None
                        }
                    };
                    encode_key(&mut self.key, text);
                }
                if !r.groups.contains_key(self.key.as_slice()) {
                    let empty = Group { rows: 0, sums: vec![(0, 0); q.columns.len()] };
                    r.groups.insert(self.key.as_slice().into(), empty);
                }
                let group = r.groups.get_mut(self.key.as_slice()).expect("group");
                group.rows += 1;
                for (c, (n, sum)) in q.columns.iter().zip(&mut group.sums) {
                    if let Val::Int(v) = &self.values[c.slot].1 {
                        *n += 1;
                        *sum += v;
                    }
                }
            }
            for (c, agg) in q.columns.iter().zip(&mut r.aggs) {
                let value = &self.values[c.slot].1;
                if c.is_time {
                    match value.epoch_ms() {
                        Some(t) => agg.add_int(t.into()),
                        None => agg.non_numeric += 1,
                    }
                    continue;
                }
                match value {
                    Val::Int(v) => agg.add_int(*v),
                    Val::Float(v) => agg.add_float(*v),
                    Val::Missing | Val::Null => {}
                    _ => agg.non_numeric += 1,
                }
            }
        }
    }
}

struct Walk<'a>(&'a mut Worker);

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E>(self, v: bool) -> Result<(), E> {
        self.0.visit(Val::Bool(v), |p| p.bools += 1);
        Ok(())
    }

    fn visit_i64<E>(self, v: i64) -> Result<(), E> {
        self.0.visit_int(v.into());
        Ok(())
    }

    fn visit_u64<E>(self, v: u64) -> Result<(), E> {
        self.0.visit_int(v.into());
        Ok(())
    }

    fn visit_f64<E>(self, v: f64) -> Result<(), E> {
        self.0.visit(Val::Float(v), |p| {
            p.agg.add_float(v);
            if p.float_examples.len() < 5 {
                p.float_examples.push(v);
            }
        });
        Ok(())
    }

    fn visit_str<E>(self, v: &str) -> Result<(), E> {
        self.0.visit_string(v);
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        self.0.visit(Val::Null, |p| p.nulls += 1);
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.0.visit(Val::Nested, |p| p.arrays += 1);
        let len = self.0.path.len();
        self.0.path.push_str("[]");
        while seq.next_element_seed(Walk(self.0))?.is_some() {}
        self.0.path.truncate(len);
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let len = self.0.path.len();
        if len > 0 {
            self.0.visit(Val::Nested, |p| p.objects += 1);
        }
        while map.next_key_seed(Key(self.0))?.is_some() {
            map.next_value_seed(Walk(self.0))?;
            self.0.path.truncate(len);
        }
        Ok(())
    }
}

/// Appends an object's key to the path. Dots inside a key are escaped.
struct Key<'a>(&'a mut Worker);

impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for Key<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a key")
    }

    fn visit_str<E>(self, key: &str) -> Result<(), E> {
        let path = &mut self.0.path;
        if !path.is_empty() {
            path.push('.');
        }
        if key.contains(['.', '\\']) {
            path.push_str(&key.replace('\\', "\\\\").replace('.', "\\."));
        } else {
            path.push_str(key);
        }
        Ok(())
    }
}

fn fill(input: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match input.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("read failed: {e}"),
        }
    }
    n
}

struct Chunker {
    tx: mpsc::SyncSender<(usize, Vec<u8>)>,
    carry: Vec<u8>,
    names: Vec<(String, u64, bool)>,
}

impl Chunker {
    /// Sends the next `size` bytes of the input, or all of it, as chunks of whole lines.
    fn file(&mut self, input: &mut impl Read, name: String, size: Option<u64>) {
        let file = self.names.len();
        let mut left = size.unwrap_or(u64::MAX);
        let mut total = 0;
        let mut ends_with_newline = true;
        while left > 0 {
            let mut buf = std::mem::take(&mut self.carry);
            let start = buf.len();
            buf.resize(start + (CHUNK_SIZE as u64).min(left) as usize, 0);
            let n = fill(input, &mut buf[start..]);
            buf.truncate(start + n);
            left -= n as u64;
            total += n as u64;
            if n == 0 {
                assert!(size.is_none(), "{name}: truncated input");
                self.carry = buf;
                break;
            }
            ends_with_newline = buf.last() == Some(&b'\n');
            match buf.iter().rposition(|b| *b == b'\n') {
                Some(end) => {
                    self.carry = buf[end + 1..].to_vec();
                    buf.truncate(end);
                    self.tx.send((file, buf)).expect("worker");
                }
                None => self.carry = buf,
            }
        }
        if !self.carry.is_empty() {
            self.tx.send((file, std::mem::take(&mut self.carry))).expect("worker");
        }
        self.names.push((name, total, ends_with_newline));
    }

    fn tar(&mut self, input: &mut impl Read) {
        let mut header = [0u8; 512];
        while fill(input, &mut header) == 512 && header.iter().any(|b| *b != 0) {
            let text = |range: std::ops::Range<usize>| {
                let field = &header[range];
                let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
                String::from_utf8_lossy(&field[..end]).into_owned()
            };
            let name = text(0..100);
            let size = u64::from_str_radix(text(124..136).trim(), 8).expect("tar size");
            match header[156] {
                b'0' | 0 => self.file(input, name, Some(size)),
                b'5' => {}
                other => panic!("{name}: tar entry of type {}", other as char),
            }
            let padding = size.next_multiple_of(512) - size;
            fill(input, &mut header[..padding as usize]);
        }
    }
}

fn main() {
    let mut raw = false;
    let mut threads = 6;
    let mut queries = None;
    let mut profile = None;
    let mut groups = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("value of the option");
        match arg.as_str() {
            "--raw" => raw = true,
            "--threads" => threads = value().parse().expect("number of threads"),
            "--queries" => queries = Some(value()),
            "--profile" => profile = Some(value()),
            "--groups" => groups = Some(std::path::PathBuf::from(value())),
            _ => panic!("unknown option {arg}"),
        }
    }
    let mut plan = queries.map_or_else(Plan::default, |path| Plan::load(&path));
    let time_slot = slot(&mut plan.fields, "t.$date");
    let plan = Arc::new(plan);

    let (tx, rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(threads * 2);
    let rx = Arc::new(Mutex::new(rx));
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            let rx = rx.clone();
            let mut worker = Worker::new(plan.clone(), profile.is_some(), time_slot);
            std::thread::spawn(move || loop {
                let next = rx.lock().expect("queue").recv();
                match next {
                    Ok((file, data)) => worker.chunk(file, &data),
                    Err(_) => return worker,
                }
            })
        })
        .collect();
    let mut chunker = Chunker { tx, carry: Vec::new(), names: Vec::new() };
    let mut input = std::io::stdin().lock();
    if raw {
        chunker.file(&mut input, "stdin".to_owned(), None);
    } else {
        chunker.tar(&mut input);
    }
    let names = chunker.names;
    drop(chunker.tx);

    let mut events = 0;
    let mut bad = 0;
    let mut bad_examples = Vec::new();
    let mut no_time = 0;
    let mut files = vec![FileStats::default(); names.len()];
    let mut results: Vec<_> = plan.queries.iter().map(QueryResult::new).collect();
    let mut paths: BTreeMap<Box<str>, PathStats> = BTreeMap::new();
    for handle in workers {
        let mut w = handle.join().expect("worker");
        bad += w.bad;
        bad_examples.append(&mut w.bad_examples);
        no_time += w.no_time;
        for (all, one) in files.iter_mut().zip(&w.files) {
            events += one.events;
            all.events += one.events;
            all.begin = [all.begin, one.begin].into_iter().flatten().min();
            all.end = [all.end, one.end].into_iter().flatten().max();
        }
        for (all, one) in results.iter_mut().zip(std::mem::take(&mut w.results)) {
            all.merge(one);
        }
        if profile.is_some() {
            let mut stats: Vec<_> = w.paths.into_iter().map(Some).collect();
            for (path, i) in w.index {
                paths.entry(path).or_default().merge(stats[i as usize].take().expect("one path"));
            }
        }
    }

    let summary = json!({
        "files": names.len(),
        "bytes": names.iter().map(|n| n.1).sum::<u64>(),
        "events": events,
        "unparsable_lines": bad,
        "unparsable_examples": bad_examples,
        "events_without_timestamp": no_time,
        "begin_ms": files.iter().filter_map(|f| f.begin).min(),
        "end_ms": files.iter().filter_map(|f| f.end).max(),
    });
    if let Some(path) = profile {
        let files: Vec<_> = names
            .iter()
            .zip(&files)
            .map(|((name, bytes, newline), f)| {
                json!({"name": name, "bytes": bytes, "ends_with_newline": newline,
                       "events": f.events, "begin_ms": f.begin, "end_ms": f.end})
            })
            .collect();
        let paths: BTreeMap<_, _> = paths.iter().map(|(k, v)| (k, v.to_json(events))).collect();
        let out = json!({"summary": summary, "files": files, "paths": paths});
        std::fs::write(path, serde_json::to_string_pretty(&out).expect("JSON")).expect("profile");
    }
    if let Some(directory) = &groups {
        std::fs::create_dir_all(directory).expect("groups directory");
        for (q, r) in plan.queries.iter().zip(&results).filter(|(q, _)| q.keys.is_some()) {
            write_groups(&directory.join(format!("{}.jsonl", q.id)), r);
        }
    }
    let results: Vec<_> = plan
        .queries
        .iter()
        .zip(&plan.specs)
        .zip(&results)
        .map(|((q, spec), r)| {
            let fields: BTreeMap<_, _> = spec["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .zip(&r.aggs)
                .map(|(f, a)| (f.as_str().expect("field name"), a.to_json()))
                .collect();
            let mut out = json!({"id": q.id, "where": spec["where"], "rows": r.rows, "fields": fields});
            if q.keys.is_some() {
                out["group"] = spec["group"].clone();
                out["groups"] = json!(r.groups.len());
                out["other_keys"] = json!(r.other_keys);
            }
            out
        })
        .collect();
    let out = json!({"summary": summary, "queries": results});
    println!("{}", serde_json::to_string_pretty(&out).expect("JSON"));
}
