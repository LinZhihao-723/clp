//! The pull cursor.

use std::ops::Range;
use std::sync::Arc;

use clp_s_format::DictionaryNeeds;
use clp_s_format::SharedBytes;
use clp_s_format::StreamDecoder;
use clp_s_format::StreamRead;
use clp_s_format::TableBytes;
use clp_s_format::TableInfo;
use clp_s_format::TableOrdinal;
use clp_s_format::TableSet;
use clp_s_io::ArchiveStorage;
use clp_s_io::StreamReadOptions;
use clp_s_io::StreamReader;
use clp_s_json::JsonRecordBuffer;
use clp_s_json::JsonTemplate;
use clp_s_query::NormalExpr;
use clp_s_resources::CancellationToken;
use clp_s_resources::PooledBuffer;
use clp_s_search::ArchiveSearchPlan;
use clp_s_search::CompiledTableFilter;
use clp_s_search::EvaluationScratch;
use clp_s_search::PlanStep;
use clp_s_search::PruneReason;
use clp_s_search::PruneReport;
use clp_s_search::SearchPlanner;
use clp_s_search::TableFilterPlan;
use clp_s_search::TerminationStage;
use clp_s_table::ColumnDemand;
use clp_s_table::ColumnSet;
use clp_s_table::LeadingColumnsSize;
use clp_s_table::LoadedColumns;
use clp_s_table::RecordId;
use clp_s_table::ResolvedProjection;
use clp_s_table::Table;
use clp_s_table::TableError;
use clp_s_table::TableLayout;
use clp_s_table::TableScanState;
use clp_s_table::TableScanner;

use crate::Archive;
use crate::LatestFirstKey;
use crate::OwnedBatch;
use crate::ReadError;
use crate::RecordBatch;
use crate::ResultOrder;
use crate::ScanRequest;
use crate::ScanStats;
use crate::batch::RecordColumns;
use crate::topk::TopK;
use crate::topk::TopKRecord;

/// Pull cursor over one archive plan; owns what it reads, so it can be moved across threads.
///
/// Batches are delivered in table-directory order, then row order; under
/// [`ResultOrder::LatestFirst`] the archive's top-k is delivered as one gathered batch sorted by
/// [`LatestFirstKey`]. A batch with no selected record is never delivered. Cancellation is checked
/// before every window.
pub struct Scan {
    archive: Archive,
    request: Arc<ScanRequest>,
    cancellation_token: CancellationToken,
    termination_stage: TerminationStage,
    prune_reason: Option<PruneReason>,
    projection: ResolvedProjection,

    /// The candidate tables, sorted by ordinal.
    candidates: Vec<Candidate>,

    reads: std::vec::IntoIter<StreamRead>,
    stream: Option<StreamCursor>,
    table: Option<TableCursor>,

    /// Whether the selected rows of the scanner's current window are being delivered.
    is_window_active: bool,

    /// The position in `buffers.selected_rows` of the first row not delivered yet.
    next_selected: usize,

    /// Whether [`Self::current`] has a batch.
    has_current: bool,

    /// The archive's top-k winners under [`ResultOrder::LatestFirst`], once collected.
    gathered: Option<OwnedBatch>,

    /// Whether the top-k winners were collected (they are delivered at most once).
    is_top_k_collected: bool,

    /// The dictionaries the demanded columns read that may not be loaded yet, loaded once a window
    /// has a selected row.
    pending_dictionary_needs: DictionaryNeeds,

    scanner: TableScanner,
    decoder: StreamDecoder,
    scratch: EvaluationScratch,
    buffers: BatchBuffers,
    stats: ScanStats,
    span: tracing::Span,
}

impl Scan {
    /// Moves to the next batch with at least one selected record.
    ///
    /// # Returns
    ///
    /// Whether a batch is available through [`Self::current`], on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::advance_to_batch`]'s return values on failure.
    /// * Forwards [`Self::advance_to_top_k`]'s return values on failure.
    pub fn advance(&mut self) -> Result<bool, ReadError> {
        let span = self.span.clone();
        let _entered = span.enter();
        self.has_current = false;
        let result = if let ResultOrder::LatestFirst { limit } = self.request.order() {
            self.advance_to_top_k(limit)
        } else {
            self.advance_to_batch()
        };
        if result.is_err() {
            self.finish();
        }
        result
    }

    /// # Returns
    ///
    /// The batch [`Self::advance`] stopped at, until the next call to [`Self::advance`].
    #[must_use]
    pub fn current(&self) -> Option<RecordBatch<'_>> {
        if !self.has_current {
            return None;
        }
        let outputs = self.request.outputs();
        if let Some(gathered) = &self.gathered {
            return Some(RecordBatch::from_gathered(gathered, outputs));
        }
        let table = self.table.as_ref()?;
        let columns = RecordColumns {
            record_ids: &self.buffers.record_ids,
            timestamps_ns: outputs
                .is_timestamp_needed
                .then_some(self.buffers.timestamps_ns.as_slice()),
            log_event_indices: outputs
                .is_log_event_idx_needed
                .then_some(self.buffers.log_event_indices.as_slice()),
            json: table.template.is_some().then_some(&self.buffers.json),
        };
        Some(RecordBatch::from_table(
            self.scanner.batch(&table.state),
            &self.buffers.selected_rows[self.buffers.delivered_rows.clone()],
            &self.archive.info().archive_id,
            columns,
        ))
    }

    /// Advances and returns the next batch.
    ///
    /// # Returns
    ///
    /// The next batch, or `None` at the end of the scan, on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::advance`]'s return values on failure.
    pub fn next_batch(&mut self) -> Result<Option<RecordBatch<'_>>, ReadError> {
        Ok(if self.advance()? {
            self.current()
        } else {
            None
        })
    }

    /// # Returns
    ///
    /// The statistics of the scan so far.
    #[must_use]
    pub const fn stats(&self) -> ScanStats {
        self.stats
    }

    /// # Returns
    ///
    /// The scan's cancellation token; cancel it from any thread to stop the scan.
    #[must_use]
    pub const fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Factory function.
    ///
    /// Plans `request` against `archive` (with `planner` if given, else with a planner of its
    /// own), loads every dictionary the filters read and plans the stream reads.
    ///
    /// # Returns
    ///
    /// The cursor on success; a pruned archive yields a cursor with no batch.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::plan`]'s return values on failure.
    /// * Forwards [`Candidate::compile`]'s return values on failure.
    /// * Forwards [`Self::load_dictionaries`]'s return values on failure.
    /// * Forwards [`StreamDecoder::new`]'s return values on failure.
    pub(crate) fn start(
        archive: Archive,
        request: Arc<ScanRequest>,
        cancellation_token: CancellationToken,
        planner: Option<&SearchPlanner>,
    ) -> Result<Self, ReadError> {
        let scan_span = tracing::debug_span!(
            "clp_s.scan",
            archive_id = % archive.info().archive_id
        );
        let config = *archive.context().config();
        let mut scan = Self {
            archive,
            request,
            cancellation_token,
            termination_stage: TerminationStage::ErtScan,
            prune_reason: None,
            projection: ResolvedProjection::Full,
            candidates: Vec::new(),
            reads: Vec::new().into_iter(),
            stream: None,
            table: None,
            is_window_active: false,
            next_selected: 0,
            has_current: false,
            gathered: None,
            is_top_k_collected: false,
            pending_dictionary_needs: DictionaryNeeds::default(),
            scanner: TableScanner::new(config.batch_num_rows),
            decoder: StreamDecoder::new().map_err(TableError::from)?,
            scratch: EvaluationScratch::default(),
            buffers: BatchBuffers::default(),
            stats: ScanStats::default(),
            span: scan_span,
        };
        let plan = {
            let _entered = tracing::debug_span!(parent: &scan.span, "clp_s.plan").entered();
            scan.plan(planner)?
        };
        let plan = match plan {
            Planned::Pruned(report) => {
                scan.termination_stage = report.stage;
                scan.prune_reason = Some(report.reason);
                return Ok(scan);
            }
            Planned::FullScan => None,
            Planned::Search(plan) => Some(plan),
        };

        let mut evaluation_dictionary_needs = DictionaryNeeds::default();
        let tables: Vec<(TableOrdinal, Option<usize>)> = if let Some(plan) = &plan {
            scan.projection = plan.projection().clone();
            evaluation_dictionary_needs = plan.filter_dictionary_needs();
            plan.tables()
                .iter()
                .enumerate()
                .map(|(index, table)| (table.table, Some(index)))
                .collect()
        } else {
            scan.archive
                .tables()
                .iter()
                .map(|info| (info.ordinal, None))
                .collect()
        };
        let num_tables = u32::try_from(scan.archive.tables().len())
            .map_err(|_| ReadError::Internal("the table directory exceeds u32 tables".into()))?;
        let mut table_set = TableSet::empty(num_tables);
        for (ordinal, plan_table) in tables {
            let filter = plan
                .as_deref()
                .zip(plan_table)
                .map(|(plan, index)| (plan, &plan.tables()[index].filter));
            let candidate = Candidate::compile(&scan, ordinal, filter)?;
            evaluation_dictionary_needs =
                evaluation_dictionary_needs.union(candidate.evaluation_dictionary_needs);
            scan.pending_dictionary_needs = scan
                .pending_dictionary_needs
                .union(candidate.dictionary_needs);
            table_set.insert(ordinal);
            scan.candidates.push(candidate);
        }
        scan.candidates.sort_by_key(|candidate| candidate.ordinal);
        scan.stats.num_tables_planned = scan.candidates.len() as u64;
        if scan.candidates.is_empty() {
            return Ok(scan);
        }
        scan.load_dictionaries(evaluation_dictionary_needs)?;
        scan.reads = scan
            .archive
            .storage()
            .index()
            .plan_reads(
                &table_set,
                evaluation_dictionary_needs.union(scan.pending_dictionary_needs),
            )
            .streams
            .into_iter();
        Ok(scan)
    }

    /// Offers every selected record of the scan to `top_k`, rendering only the records it keeps.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::offer_window_rows`]'s return values on failure.
    /// * Forwards [`Self::open_window`]'s return values on failure.
    /// * Forwards [`Self::open_table`]'s return values on failure.
    /// * Forwards [`Self::open_stream`]'s return values on failure.
    pub(crate) fn collect_top_k(&mut self, top_k: &mut TopK) -> Result<(), ReadError> {
        let span = self.span.clone();
        let _entered = span.enter();
        let result = self.offer_every_record(top_k);
        if result.is_err() {
            self.finish();
        }
        result
    }

    /// # Returns
    ///
    /// The stage at which the scan of the archive ends (or ended).
    pub(crate) const fn termination_stage(&self) -> TerminationStage {
        self.termination_stage
    }

    /// # Returns
    ///
    /// Why planning proved the archive empty, if it did.
    pub(crate) const fn prune_reason(&self) -> Option<PruneReason> {
        self.prune_reason
    }

    /// Plans the request: a query that folds to a constant with full projection needs no
    /// planner; anything else goes through stages A-D.
    ///
    /// # Returns
    ///
    /// The planning outcome on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`ScanRequest::search_planner`]'s return values on failure.
    /// * Forwards [`clp_s_search::ArchivePlanner::advance`]'s return values on failure.
    /// * Forwards [`Self::load_dictionaries`]'s return values on failure.
    fn plan(&mut self, planner: Option<&SearchPlanner>) -> Result<Planned, ReadError> {
        if !self.request.requires_search_planner() {
            return Ok(match self.request.query().root() {
                NormalExpr::MatchNone => Planned::Pruned(PruneReport {
                    stage: TerminationStage::LogicallyFalse,
                    reason: PruneReason::LogicallyFalse,
                }),
                _ => Planned::FullScan,
            });
        }
        let own_planner;
        let planner = if let Some(planner) = planner {
            planner
        } else {
            own_planner = self.request.search_planner()?;
            &own_planner
        };
        if let Some(report) = planner.prune_on_metadata(self.archive.storage().index().metadata()) {
            return Ok(Planned::Pruned(report));
        }
        let mut archive_planner = planner.plan_archive(Arc::clone(self.archive.archive_tables()));
        loop {
            match archive_planner.advance()? {
                PlanStep::NeedsDictionaries(needs) => self.load_dictionaries(needs)?,
                PlanStep::Pruned(report) => return Ok(Planned::Pruned(report)),
                PlanStep::Planned(plan) => return Ok(Planned::Search(plan)),
            }
        }
    }

    /// Loads the dictionaries of `needs` into the archive, counting the bytes read.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`clp_s_io::ArchiveStorage::load_dictionaries`]'s return values on failure.
    fn load_dictionaries(&mut self, needs: DictionaryNeeds) -> Result<(), ReadError> {
        let storage = self.archive.storage();
        let num_bytes_read_before = storage.num_bytes_read();
        let result = storage.load_dictionaries(needs, &self.cancellation_token);
        self.stats.num_bytes_read += storage
            .num_bytes_read()
            .saturating_sub(num_bytes_read_before);
        Ok(result?)
    }

    /// Moves to the next batch, opening windows, tables and streams as needed.
    ///
    /// # Returns
    ///
    /// Whether a batch is available on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::deliver_window_rows`]'s return values on failure.
    /// * Forwards [`Self::open_window`]'s return values on failure.
    /// * Forwards [`Self::open_table`]'s return values on failure.
    /// * Forwards [`Self::open_stream`]'s return values on failure.
    fn advance_to_batch(&mut self) -> Result<bool, ReadError> {
        loop {
            if self.deliver_window_rows()? {
                self.has_current = true;
                return Ok(true);
            }
            if self.open_window()? || self.open_table()? || self.open_stream()? {
                continue;
            }
            return Ok(false);
        }
    }

    /// Collects the archive's top-`limit` winners on the first call and makes them the current
    /// batch.
    ///
    /// # Returns
    ///
    /// Whether the winners are available through [`Self::current`] on success; `false` once they
    /// were delivered or if no record matched.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::offer_every_record`]'s return values on failure.
    /// * Forwards [`TopK::into_batch`]'s return values on failure.
    fn advance_to_top_k(&mut self, limit: std::num::NonZeroU32) -> Result<bool, ReadError> {
        if self.is_top_k_collected {
            self.gathered = None;
            return Ok(false);
        }
        self.is_top_k_collected = true;
        let mut top_k = TopK::new(limit);
        self.offer_every_record(&mut top_k)?;
        let gathered = top_k.into_batch()?;
        if 0 == gathered.num_records() {
            return Ok(false);
        }
        self.gathered = Some(gathered);
        self.has_current = true;
        Ok(true)
    }

    /// Offers every selected record of the remaining windows, tables and streams to `top_k`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Self::offer_window_rows`]'s return values on failure.
    /// * Forwards [`Self::open_window`]'s return values on failure.
    /// * Forwards [`Self::open_table`]'s return values on failure.
    /// * Forwards [`Self::open_stream`]'s return values on failure.
    fn offer_every_record(&mut self, top_k: &mut TopK) -> Result<(), ReadError> {
        loop {
            if self.is_window_active {
                self.is_window_active = false;
                self.offer_window_rows(top_k)?;
                continue;
            }
            if self.open_window()? || self.open_table()? || self.open_stream()? {
                continue;
            }
            return Ok(());
        }
    }

    /// Offers the selected rows of the current window to `top_k`, rendering a row only if
    /// `top_k` keeps it.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if a window is active without a table, or a rendered record is
    ///   missing.
    /// * Forwards [`clp_s_table::TableBatch::record_timestamp_ns`]'s return values on failure.
    /// * Forwards [`clp_s_table::TableBatch::record_id`]'s return values on failure.
    /// * Forwards [`clp_s_table::TableBatch::log_event_idx`]'s return values on failure.
    /// * Forwards [`JsonTemplate::bind`]'s return values on failure.
    /// * Forwards [`clp_s_json::BoundJsonTemplate::write_rows`]'s return values on failure.
    fn offer_window_rows(&mut self, top_k: &mut TopK) -> Result<(), ReadError> {
        let Some(table) = &self.table else {
            return Err(ReadError::Internal(
                "a window is active without a table".into(),
            ));
        };
        let batch = self.scanner.batch(&table.state);
        let archive_id = &self.archive.info().archive_id;
        let is_log_event_idx_needed = self.request.outputs().is_log_event_idx_needed;
        let BatchBuffers {
            selected_rows,
            json,
            ..
        } = &mut self.buffers;
        let mut bound = None;
        for row in selected_rows.iter().copied() {
            let timestamp_ns = batch.record_timestamp_ns(row)?;
            let key_timestamp = timestamp_ns.map(LatestFirstKey::timestamp_ms_of);
            let record_id = batch.record_id(row)?;
            if !top_k.admits(key_timestamp, archive_id, record_id) {
                continue;
            }
            let rendered = match &table.template {
                None => None,
                Some(template) => {
                    let bound = match &mut bound {
                        Some(bound) => bound,
                        None => bound.insert(template.bind(batch, self.archive.render_context())?),
                    };
                    json.clear();
                    bound.write_rows(std::slice::from_ref(&row), json)?;
                    let text = json.record(0).ok_or_else(|| {
                        ReadError::Internal("a rendered top-k record is missing".into())
                    })?;
                    self.stats.num_records_rendered += 1;
                    Some(Box::from(text))
                }
            };
            let log_event_idx = if is_log_event_idx_needed {
                batch.log_event_idx(row)?
            } else {
                None
            };
            top_k.offer(TopKRecord {
                key: LatestFirstKey {
                    timestamp_ms: key_timestamp,
                    archive_id: archive_id.clone(),
                    record_id,
                },
                timestamp_ns,
                log_event_idx,
                json: rendered,
            });
        }
        Ok(())
    }

    /// Materializes the next batch of the current window's selected rows: every remaining row,
    /// or, with JSON, rows until the rendered records reach the configured batch size.
    ///
    /// # Returns
    ///
    /// Whether a batch was materialized on success; `false` once the window is exhausted.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if a window is active without a table.
    /// * Forwards [`JsonTemplate::bind`]'s return values on failure.
    /// * Forwards [`clp_s_json::BoundJsonTemplate::write_rows`]'s return values on failure.
    /// * Forwards [`clp_s_table::TableBatch::record_id`]'s return values on failure.
    /// * Forwards [`clp_s_table::TableBatch::record_timestamp_ns`]'s return values on failure.
    /// * Forwards [`clp_s_table::TableBatch::log_event_idx`]'s return values on failure.
    fn deliver_window_rows(&mut self) -> Result<bool, ReadError> {
        let begin = self.next_selected;
        if !self.is_window_active || begin >= self.buffers.selected_rows.len() {
            self.is_window_active = false;
            return Ok(false);
        }
        let Some(table) = &self.table else {
            return Err(ReadError::Internal(
                "a window is active without a table".into(),
            ));
        };
        let batch = self.scanner.batch(&table.state);
        let BatchBuffers {
            selected_rows,
            delivered_rows,
            record_ids,
            timestamps_ns,
            log_event_indices,
            json,
        } = &mut self.buffers;
        let rows = &selected_rows[begin..];
        let num_rows = if let Some(template) = &table.template {
            let max_rendered_batch_size = self.archive.context().config().max_rendered_batch_size;
            json.clear();
            let bound = template.bind(batch, self.archive.render_context())?;
            let mut num_rows = 0;
            for row in rows {
                bound.write_rows(std::slice::from_ref(row), json)?;
                num_rows += 1;
                if json.byte_size() >= max_rendered_batch_size {
                    break;
                }
            }
            self.stats.num_records_rendered += num_rows as u64;
            num_rows
        } else {
            rows.len()
        };
        let rows = &rows[..num_rows];

        let outputs = self.request.outputs();
        record_ids.clear();
        timestamps_ns.clear();
        log_event_indices.clear();
        for row in rows {
            record_ids.push(batch.record_id(*row)?);
        }
        if outputs.is_timestamp_needed {
            for row in rows {
                timestamps_ns.push(batch.record_timestamp_ns(*row)?);
            }
        }
        if outputs.is_log_event_idx_needed {
            for row in rows {
                log_event_indices.push(batch.log_event_idx(*row)?);
            }
        }
        *delivered_rows = begin..begin + num_rows;
        self.next_selected = delivered_rows.end;
        Ok(true)
    }

    /// Decodes windows of the current table until one has a selected row.
    ///
    /// # Returns
    ///
    /// Whether a window with a selected row is active on success; `false` once the table is
    /// exhausted (or there is none).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Resource`] if the scan's token is cancelled.
    /// * [`ReadError::Internal`] if the table being scanned is missing after its tail is loaded.
    /// * Forwards [`Self::decode_window_rows`]'s return values on failure.
    /// * Forwards [`TableScanner::next_window`]'s return values on failure.
    /// * Forwards [`CompiledTableFilter::evaluate`]'s return values on failure.
    /// * Forwards [`Self::load_table_tail`]'s return values on failure.
    /// * Forwards [`TableScanner::finish_window`]'s return values on failure.
    /// * Forwards [`Self::load_dictionaries`]'s return values on failure.
    fn open_window(&mut self) -> Result<bool, ReadError> {
        loop {
            let Some(table) = &mut self.table else {
                return Ok(false);
            };
            if table
                .streamed
                .is_some_and(|rows| rows.num_rows <= table.state.next_row())
                && !table.state.is_finished()
            {
                self.decode_window_rows()?;
                continue;
            }
            let candidate = &self.candidates[table.candidate];
            self.cancellation_token.check()?;
            let Some(window) = self.scanner.next_window(&mut table.state)? else {
                self.table = None;
                return Ok(false);
            };
            self.stats.num_rows_scanned += u64::from(window.columns.num_rows());
            match &candidate.filter {
                None => window.selected.select_all(),
                Some(filter) => filter.evaluate(window, &mut self.scratch)?,
            }
            if table.state.is_output_deferred()
                && 0 != self.scanner.batch(&table.state).selection().count()
            {
                self.load_table_tail()?;
            }
            let Some(table) = &self.table else {
                return Err(ReadError::Internal(
                    "the table being scanned is missing".into(),
                ));
            };
            let num_selected = self.scanner.finish_window(&table.state)?;
            if 0 == num_selected {
                continue;
            }
            self.load_dictionaries(self.pending_dictionary_needs)?;
            self.pending_dictionary_needs = DictionaryNeeds::default();
            let Some(table) = &self.table else {
                return Err(ReadError::Internal(
                    "the table being scanned is missing".into(),
                ));
            };
            self.stats.num_records_selected += u64::from(num_selected);
            self.buffers.selected_rows.clear();
            self.scanner
                .batch(&table.state)
                .selection()
                .extend_indices(&mut self.buffers.selected_rows);
            self.next_selected = 0;
            self.is_window_active = true;
            return Ok(true);
        }
    }

    /// Loads the next needed table of the current stream and starts scanning it.
    ///
    /// # Returns
    ///
    /// Whether a table was started on success; `false` once the stream is exhausted (or there is
    /// none).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Resource`] if the scan's token is cancelled.
    /// * [`ReadError::Internal`] if the table is missing from the directory.
    /// * Forwards [`TableBytes::new`]'s return values on failure.
    /// * Forwards [`TableBytes::new_prefix`]'s return values on failure.
    /// * Forwards [`Table::load_column_rows`]'s return values on failure.
    /// * Forwards [`Table::load_columns`]'s return values on failure.
    /// * Forwards [`Table::load`]'s return values on failure.
    /// * Forwards [`Self::candidate_index`]'s return values on failure.
    /// * Forwards [`clp_s_json::RenderContext::template`]'s return values on failure.
    fn open_table(&mut self) -> Result<bool, ReadError> {
        let Some(stream) = &mut self.stream else {
            return Ok(false);
        };
        let Some(ordinal) = stream.tables.next() else {
            self.stream = None;
            return Ok(false);
        };
        self.cancellation_token.check()?;
        let tables = self.archive.archive_tables();
        let info =
            *tables.index().tables().table(ordinal).ok_or_else(|| {
                ReadError::Internal(format!("table {ordinal:?} is missing").into())
            })?;
        let bytes = if stream.reader.is_some() {
            TableBytes::new_prefix(&stream.bytes, info)
        } else {
            TableBytes::new(&stream.bytes, info)
        }
        .map_err(TableError::from)?;
        let (table, streamed) = match &mut stream.retained {
            Some(retained) if stream.tables.as_slice().is_empty() => {
                match retained.streamed.take() {
                    Some(rows) => (
                        Table::load_column_rows(
                            Arc::clone(tables),
                            bytes,
                            &retained.columns,
                            rows.num_rows,
                        )?,
                        Some(rows),
                    ),
                    None => (
                        Table::load_columns(Arc::clone(tables), bytes, &retained.columns)?,
                        None,
                    ),
                }
            }
            _ => (Table::load(Arc::clone(tables), bytes)?, None),
        };
        let table = Arc::new(table);
        let candidate = self.candidate_index(ordinal)?;
        let template = if self.request.outputs().is_json_needed {
            Some(self.archive.render_context().template(
                ordinal,
                &self.projection,
                &self.request.json_options(),
            )?)
        } else {
            None
        };
        let state = self
            .scanner
            .start(table, Arc::clone(&self.candidates[candidate].demand));
        self.table = Some(TableCursor {
            state,
            candidate,
            template,
            streamed,
        });
        self.stats.num_tables_scanned += 1;
        Ok(true)
    }

    /// Releases the current stream and decodes the next planned one: up to the end of its last
    /// table, or, if the scan reads only the leading columns of that table, up to the end of the
    /// columns needed before any of its rows is selected, or up to the first row of the last of
    /// those columns if the decode keeps only them and that column is decoded as the scan reaches
    /// its rows.
    ///
    /// # Returns
    ///
    /// Whether a stream was decoded on success; `false` once every planned stream was read.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Resource`] if the scan's token is cancelled.
    /// * Forwards [`Self::leading_columns_to_decode`]'s return values on failure.
    /// * Forwards [`crate::ReaderContext::acquire_stream_buffer`]'s return values on failure.
    /// * Forwards [`clp_s_io::ArchiveStorage::read_stream`]'s return values on failure.
    /// * Forwards [`clp_s_io::ArchiveStorage::begin_stream`]'s return values on failure.
    /// * Forwards [`LeadingColumns::begin_decode`]'s return values on failure.
    fn open_stream(&mut self) -> Result<bool, ReadError> {
        self.stream = None;
        let Some(read) = self.reads.next() else {
            return Ok(false);
        };
        self.cancellation_token.check()?;
        let leading_columns = self.leading_columns_to_decode(&read)?;
        let retained = leading_columns
            .as_ref()
            .and_then(|leading_columns| leading_columns.retained.as_ref());
        let buffer = self.archive.context().acquire_stream_buffer(
            retained.map_or(read.decoded_prefix_size, |retained| retained.size),
        )?;
        let options = self.stream_read_options();
        let storage = self.archive.storage();
        let num_bytes_read_before = storage.num_bytes_read();
        let result = match &leading_columns {
            None => storage
                .read_stream(&read, &mut self.decoder, buffer, &options)
                .map(|bytes| (bytes, None))
                .map_err(ReadError::from),
            Some(leading_columns) => leading_columns
                .begin_decode(storage, &mut self.decoder, &read, buffer, &options)
                .map(|mut reader| (reader.share(), Some(reader))),
        };
        self.stats.num_bytes_read += storage
            .num_bytes_read()
            .saturating_sub(num_bytes_read_before);
        let (bytes, reader) = result?;
        self.stats.num_streams_decoded += 1;
        self.stats.num_decoded_bytes += reader
            .as_ref()
            .map_or(bytes.len() as u64, StreamReader::num_decoded_bytes);
        self.stream = Some(StreamCursor {
            bytes,
            tables: read.tables.into_iter(),
            decoded_prefix_size: read.decoded_prefix_size,
            reader,
            retained: leading_columns.and_then(|leading_columns| leading_columns.retained),
        });
        Ok(true)
    }

    /// Decodes the rest of the current table, which was loaded from a prefix of its bytes or from
    /// its filter columns without some output columns, and resumes its scan at the current window.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if no table, stream or stream decode is in progress.
    /// * Forwards [`clp_s_table::ArchiveTables::layout`]'s return values on failure.
    /// * Forwards [`StreamReader::restart`]'s return values on failure.
    /// * Forwards [`LeadingColumns::decode`]'s return values on failure.
    /// * Forwards [`TableBytes::new_prefix`]'s return values on failure.
    /// * Forwards [`Table::load_after`]'s return values on failure.
    /// * Forwards [`TableScanner::resume`]'s return values on failure.
    fn load_table_tail(&mut self) -> Result<(), ReadError> {
        let missing = || ReadError::Internal("a deferred table has no stream decode".into());
        let TableCursor {
            state,
            candidate,
            template,
            ..
        } = self.table.take().ok_or_else(missing)?;
        let info = *state.table().info();
        let mut loaded_columns = state.table().loaded_columns();
        let suspended = state.suspend();
        let (mut reader, decoded_prefix_size, is_retained) = {
            let stream = self.stream.as_mut().ok_or_else(missing)?;
            stream.bytes = SharedBytes::new();
            (
                stream.reader.take().ok_or_else(missing)?,
                stream.decoded_prefix_size,
                stream.retained.take().is_some(),
            )
        };
        let tables = Arc::clone(self.archive.archive_tables());
        let layout = tables.layout(info.ordinal)?;
        let num_decoded_bytes_before = reader.num_decoded_bytes();
        if is_retained || !reader.try_reclaim() {
            let context = self.archive.context();
            reader.restart(&mut self.decoder, || {
                context.acquire_stream_buffer(decoded_prefix_size)
            })?;
        }
        if is_retained {
            loaded_columns = LoadedColumns::default();
        }
        let options = self.stream_read_options();
        let storage = self.archive.storage();
        let num_bytes_read_before = storage.num_bytes_read();
        let leading_columns = LeadingColumns {
            info,
            layout,
            num_columns: self.candidates[candidate].num_demanded_columns,
            retained: None,
        };
        let result = leading_columns.decode(storage, &mut self.decoder, &mut reader, &options);
        self.stats.num_bytes_read += storage
            .num_bytes_read()
            .saturating_sub(num_bytes_read_before);
        result?;
        self.stats.num_decoded_bytes += reader
            .num_decoded_bytes()
            .saturating_sub(num_decoded_bytes_before);
        let bytes = reader.share();
        let table_bytes = TableBytes::new_prefix(&bytes, info).map_err(TableError::from)?;
        self.stream.as_mut().ok_or_else(missing)?.bytes = bytes;
        let table = Arc::new(Table::load_after(tables, table_bytes, loaded_columns)?);
        let state = self.scanner.resume(suspended, table)?;
        self.table = Some(TableCursor {
            state,
            candidate,
            template,
            streamed: None,
        });
        Ok(())
    }

    /// Decodes the last retained column of the current table through the rows of its next
    /// [`NUM_STREAMED_WINDOWS`] windows, and reloads the table with them.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if no table, stream or stream decode is in progress, or if the
    ///   table's rows are not streamed.
    /// * Forwards [`Self::reclaim_retained_buffer`]'s return values on failure.
    /// * Forwards [`ArchiveStorage::decode_stream_to`]'s return values on failure.
    /// * Forwards [`TableBytes::new_prefix`]'s return values on failure.
    /// * Forwards [`Table::load_column_rows`]'s return values on failure.
    fn decode_window_rows(&mut self) -> Result<(), ReadError> {
        let missing = || ReadError::Internal("a streamed table has no stream decode".into());
        let TableCursor {
            state,
            candidate,
            template,
            streamed,
        } = self.table.take().ok_or_else(missing)?;
        let mut streamed = streamed.ok_or_else(missing)?;
        let info = *state.table().info();
        let num_rows = state
            .next_row()
            .saturating_add(
                self.scanner
                    .batch_num_rows()
                    .get()
                    .saturating_mul(NUM_STREAMED_WINDOWS),
            )
            .min(info.num_rows);
        let suspended = state.suspend();
        self.reclaim_retained_buffer()?;
        let options = self.stream_read_options();
        let stream = self.stream.as_mut().ok_or_else(missing)?;
        let (Some(reader), Some(retained)) = (&mut stream.reader, &stream.retained) else {
            return Err(missing());
        };
        let storage = self.archive.storage();
        let num_bytes_read_before = storage.num_bytes_read();
        let num_decoded_bytes_before = reader.num_decoded_bytes();
        let result = storage.decode_stream_to(
            reader,
            &mut self.decoder,
            streamed.begin + u64::from(num_rows) * streamed.value_size,
            &options,
        );
        self.stats.num_bytes_read += storage
            .num_bytes_read()
            .saturating_sub(num_bytes_read_before);
        result?;
        self.stats.num_decoded_bytes += reader
            .num_decoded_bytes()
            .saturating_sub(num_decoded_bytes_before);
        let bytes = reader.share();
        let table_bytes = TableBytes::new_prefix(&bytes, info).map_err(TableError::from)?;
        stream.bytes = bytes;
        let table = Table::load_column_rows(
            Arc::clone(self.archive.archive_tables()),
            table_bytes,
            &retained.columns,
            num_rows,
        )?;
        streamed.num_rows = num_rows;
        self.table = Some(TableCursor {
            state: self
                .scanner
                .resume_at_next_window(suspended, Arc::new(table)),
            candidate,
            template,
            streamed: Some(streamed),
        });
        Ok(())
    }

    /// Drops the current stream's shared bytes and takes its decode buffer back, or, if a table of
    /// the stream is still held elsewhere, continues the decode in a newly reserved buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if no stream decode that keeps only some columns is in progress.
    /// * Forwards [`crate::ReaderContext::acquire_stream_buffer`]'s return values on failure.
    /// * Forwards [`StreamReader::continue_in`]'s return values on failure.
    fn reclaim_retained_buffer(&mut self) -> Result<(), ReadError> {
        let missing = || ReadError::Internal("no retained stream decode is in progress".into());
        let context = self.archive.context();
        let stream = self.stream.as_mut().ok_or_else(missing)?;
        stream.bytes = SharedBytes::new();
        let (Some(reader), Some(retained)) = (&mut stream.reader, &stream.retained) else {
            return Err(missing());
        };
        if !reader.try_reclaim() {
            reader.continue_in(context.acquire_stream_buffer(retained.size)?)?;
        }
        Ok(())
    }

    /// Decides how much of the last table of `read` to decode before scanning it.
    ///
    /// # Returns
    ///
    /// On success, the leading columns of the last table to decode first, or `None` if the scan
    /// reads all of its columns: its filter columns if rows may be rejected and other demanded
    /// columns follow them, else every demanded column.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if the table is missing from the directory.
    /// * Forwards [`Self::candidate_index`]'s return values on failure.
    /// * Forwards [`clp_s_table::ArchiveTables::layout`]'s return values on failure.
    /// * Forwards [`RetainedColumns::plan`]'s return values on failure.
    fn leading_columns_to_decode(
        &self,
        read: &StreamRead,
    ) -> Result<Option<LeadingColumns>, ReadError> {
        let Some(&ordinal) = read.tables.last() else {
            return Ok(None);
        };
        let candidate = &self.candidates[self.candidate_index(ordinal)?];
        let (num_columns, columns) = if candidate.filter.is_some()
            && candidate.num_evaluation_columns < candidate.num_demanded_columns
        {
            (
                candidate.num_evaluation_columns,
                candidate.demand.evaluation(),
            )
        } else {
            (candidate.num_demanded_columns, &candidate.demanded)
        };
        if num_columns == candidate.num_columns {
            return Ok(None);
        }
        let tables = self.archive.archive_tables();
        let info =
            *tables.index().tables().table(ordinal).ok_or_else(|| {
                ReadError::Internal(format!("table {ordinal:?} is missing").into())
            })?;
        let layout = tables.layout(ordinal)?;
        let retained = RetainedColumns::plan(&info, &layout, columns)?;
        Ok(Some(LeadingColumns {
            info,
            layout,
            num_columns,
            retained,
        }))
    }

    /// # Returns
    ///
    /// The index in the scan's candidates of table `ordinal` on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`ReadError::Internal`] if the read plan names a table that is not a candidate.
    fn candidate_index(&self, ordinal: TableOrdinal) -> Result<usize, ReadError> {
        self.candidates
            .binary_search_by_key(&ordinal, |candidate| candidate.ordinal)
            .map_err(|_| {
                ReadError::Internal(
                    format!("the read plan names table {ordinal:?}, which is not a candidate")
                        .into(),
                )
            })
    }

    /// # Returns
    ///
    /// The options of the scan's stream reads.
    fn stream_read_options(&self) -> StreamReadOptions {
        StreamReadOptions {
            chunk_size: self.archive.context().config().stream_chunk_size,
            cancellation_token: self.cancellation_token.clone(),
        }
    }

    /// Drops every cursor so the scan delivers nothing more.
    fn finish(&mut self) {
        self.is_window_active = false;
        self.table = None;
        self.stream = None;
        self.reads = Vec::new().into_iter();
    }
}

impl std::fmt::Debug for Scan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Scan")
            .field("archive_id", &self.archive.info().archive_id)
            .field("termination_stage", &self.termination_stage)
            .field("prune_reason", &self.prune_reason)
            .field("num_candidates", &self.candidates.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// The number of windows of a streamed column decoded at a time: their rows stay in the core's L2
/// cache until the scan evaluates them, and the decode stops less often.
const NUM_STREAMED_WINDOWS: u32 = 4;

/// One candidate table of a scan.
#[derive(Debug)]
struct Candidate {
    ordinal: TableOrdinal,

    /// The compiled residual filter, or `None` if every row matches.
    filter: Option<CompiledTableFilter>,

    demand: Arc<ColumnDemand>,

    /// The columns the scan reads: the demand plus the `log_event_idx` column.
    demanded: ColumnSet,

    evaluation_dictionary_needs: DictionaryNeeds,
    dictionary_needs: DictionaryNeeds,

    /// The number of leading columns that hold every column the filter reads.
    num_evaluation_columns: usize,

    /// The number of leading columns that hold every column the scan reads.
    num_demanded_columns: usize,

    num_columns: usize,
}

impl Candidate {
    /// Factory function.
    ///
    /// Compiles the filter of table `ordinal` (`None` if every row matches) and derives its column
    /// demand: the filter's columns for evaluation; the projected columns (with JSON), the
    /// record-timestamp column (with timestamps or under [`ResultOrder::LatestFirst`]) for output.
    ///
    /// # Returns
    ///
    /// The candidate on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`clp_s_table::ArchiveTables::layout`]'s return values on failure.
    /// * Forwards [`CompiledTableFilter::compile`]'s return values on failure.
    fn compile(
        scan: &Scan,
        ordinal: TableOrdinal,
        filter: Option<(&ArchiveSearchPlan, &TableFilterPlan)>,
    ) -> Result<Self, ReadError> {
        let layout = scan.archive.archive_tables().layout(ordinal)?;
        let filter = match filter {
            None | Some((_, TableFilterPlan::MatchAll)) => None,
            Some((plan, TableFilterPlan::Residual(residual))) => {
                Some(CompiledTableFilter::compile(plan, residual, &layout)?)
            }
        };
        let num_columns = layout.num_columns();
        let evaluation = filter.as_ref().map_or_else(
            || ColumnSet::empty(num_columns),
            |filter| filter.required_columns().clone(),
        );
        let outputs = scan.request.outputs();
        let mut output = if outputs.is_json_needed {
            scan.projection.output_columns(&layout)
        } else {
            ColumnSet::empty(num_columns)
        };
        if scan.request.is_timestamp_needed()
            && let Some(column) = layout.record_timestamp_column()
        {
            output.insert(column);
        }
        let num_evaluation_columns = evaluation.num_leading_columns();
        let mut demanded = output.clone();
        demanded.union_with(&evaluation);
        if let Some(column) = layout.log_event_idx_column() {
            demanded.insert(column);
        }
        let demand = ColumnDemand::new(evaluation, output);
        Ok(Self {
            ordinal,
            filter,
            evaluation_dictionary_needs: demand.evaluation().dictionary_needs(&layout),
            dictionary_needs: demand.dictionary_needs(&layout),
            demand: Arc::new(demand),
            num_evaluation_columns,
            num_demanded_columns: demanded.num_leading_columns(),
            demanded,
            num_columns: layout.columns().len(),
        })
    }
}

/// The outcome of planning one archive.
enum Planned {
    Pruned(PruneReport),

    /// Every table, every row.
    FullScan,

    Search(Arc<ArchiveSearchPlan>),
}

/// The decoded stream whose tables are being scanned.
#[derive(Debug)]
struct StreamCursor {
    /// The decoded prefix of the stream.
    bytes: SharedBytes,

    /// The needed tables of the stream not started yet.
    tables: std::vec::IntoIter<TableOrdinal>,

    /// The planned prefix of the stream: the end of its last needed table.
    decoded_prefix_size: u64,

    /// The decode of the stream, kept while its last table is decoded only up to some leading
    /// columns.
    reader: Option<StreamReader>,

    /// The bytes the decode keeps, if it keeps only the needed columns of the last table; the
    /// rows it streams move to the last table's cursor once that table is started.
    retained: Option<RetainedColumns>,
}

/// The leading columns of one table to decode.
#[derive(Debug)]
struct LeadingColumns {
    info: TableInfo,
    layout: Arc<TableLayout>,
    num_columns: usize,

    /// The bytes the decode keeps, if it keeps only those of the needed columns of the table.
    retained: Option<RetainedColumns>,
}

impl LeadingColumns {
    /// Begins the decode of `read`, whose last table these columns belong to, and decodes it
    /// through them.
    ///
    /// # Returns
    ///
    /// The stream decode on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`ArchiveStorage::begin_stream`]'s return values on failure.
    /// * Forwards [`ArchiveStorage::begin_retaining_stream`]'s return values on failure.
    /// * Forwards [`Self::decode`]'s return values on failure.
    fn begin_decode(
        &self,
        storage: &ArchiveStorage,
        decoder: &mut StreamDecoder,
        read: &StreamRead,
        buffer: PooledBuffer,
        options: &StreamReadOptions,
    ) -> Result<StreamReader, ReadError> {
        let mut reader = match &self.retained {
            None => storage.begin_stream(read, decoder, buffer, options)?,
            Some(retained) => {
                storage.begin_retaining_stream(read, &retained.ranges, decoder, buffer, options)?
            }
        };
        self.decode(storage, decoder, &mut reader, options)?;
        Ok(reader)
    }

    /// Decodes `reader` until it holds these columns, measuring them from the bytes as they are
    /// decoded unless the decode keeps only the needed columns, and then stopping at the first row
    /// of the last of them if it is decoded as the scan reaches its rows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`TableLayout::leading_columns_size`]'s return values on failure.
    /// * Forwards [`ArchiveStorage::decode_stream_to`]'s return values on failure.
    fn decode(
        &self,
        storage: &ArchiveStorage,
        decoder: &mut StreamDecoder,
        reader: &mut StreamReader,
        options: &StreamReadOptions,
    ) -> Result<(), ReadError> {
        if let Some(retained) = &self.retained {
            let target = retained
                .streamed
                .map_or(retained.end, |streamed| streamed.begin);
            return Ok(storage.decode_stream_to(reader, decoder, target, options)?);
        }
        let table_begin = usize::try_from(self.info.stream_offset).unwrap_or(usize::MAX);
        loop {
            let prefix = reader.decoded().get(table_begin..).unwrap_or_default();
            let size = self
                .layout
                .leading_columns_size(&self.info, prefix, self.num_columns)?;
            let (size, is_known) = match size {
                LeadingColumnsSize::Known(size) => (size, true),
                LeadingColumnsSize::AtLeast(size) => (size, false),
            };
            storage.decode_stream_to(reader, decoder, self.info.stream_offset + size, options)?;
            if is_known {
                return Ok(());
            }
        }
    }
}

/// The bytes of a stream that a decode keeps when the scan needs only some columns of its last
/// table before any of their rows is selected.
#[derive(Debug)]
struct RetainedColumns {
    columns: ColumnSet,

    /// The stream ranges kept: the tables before the last one, then the columns.
    ranges: Vec<Range<u64>>,

    /// The number of bytes kept.
    size: u64,

    /// The end in the stream of the leading columns of the table that hold `columns`.
    end: u64,

    /// The rows of the last of `columns`, if it holds one value per row: they are decoded as the
    /// scan reaches them.
    streamed: Option<StreamedRows>,
}

impl RetainedColumns {
    /// Factory function.
    ///
    /// Plans a decode through the leading columns of the table `info`, the last of its stream,
    /// that keeps the tables before it and only `columns` of it.
    ///
    /// # Returns
    ///
    /// On success, the plan, or `None` if one of the leading columns that hold `columns` is an
    /// encoded-text column (its size is stored in the stream), or if `columns` take at least half
    /// of the bytes of those leading columns.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`TableLayout::leading_column_ranges`]'s return values on failure.
    fn plan(
        info: &TableInfo,
        layout: &TableLayout,
        columns: &ColumnSet,
    ) -> Result<Option<Self>, ReadError> {
        let Some(column_ranges) =
            layout.leading_column_ranges(info, columns.num_leading_columns())?
        else {
            return Ok(None);
        };
        let table_begin = info.stream_offset;
        let leading_size = column_ranges.last().map_or(0, |range| range.end);
        let mut ranges: Vec<Range<u64>> = Vec::new();
        if 0 < table_begin {
            ranges.push(0..table_begin);
        }
        let mut columns_size = 0;
        for column in columns.iter() {
            let range = &column_ranges[column.get() as usize];
            columns_size += range.end - range.start;
            let range = table_begin + range.start..table_begin + range.end;
            match ranges.last_mut() {
                Some(last) if last.end == range.start => last.end = range.end,
                _ => ranges.push(range),
            }
        }
        if leading_size <= columns_size.saturating_mul(2) {
            return Ok(None);
        }
        let streamed = columns.iter().last().and_then(|column| {
            Some(StreamedRows {
                begin: table_begin + column_ranges[column.get() as usize].start,
                value_size: layout
                    .columns()
                    .get(column.get() as usize)?
                    .encoding
                    .value_size()?,
                num_rows: 0,
            })
        });
        Ok(Some(Self {
            columns: columns.clone(),
            ranges,
            size: table_begin + columns_size,
            end: table_begin + leading_size,
            streamed,
        }))
    }
}

/// The table being scanned.
#[derive(Debug)]
struct TableCursor {
    state: TableScanState,

    /// The index of the table in the scan's candidates.
    candidate: usize,

    /// The template rendering the table's records, if JSON is needed.
    template: Option<Arc<JsonTemplate>>,

    /// The rows of the last of the table's retained columns, if they are decoded as the scan
    /// reaches them.
    streamed: Option<StreamedRows>,
}

/// The rows of the last column of a retained decode, decoded a few windows at a time.
#[derive(Clone, Copy, Debug)]
struct StreamedRows {
    /// The stream offset of the first row.
    begin: u64,

    value_size: u64,

    /// The number of leading rows decoded.
    num_rows: u32,
}

/// Reusable per-scan buffers of the delivered batch.
#[derive(Debug, Default)]
struct BatchBuffers {
    /// The selected rows of the current window.
    selected_rows: Vec<u32>,

    /// The positions in `selected_rows` of the rows of the delivered batch.
    delivered_rows: Range<usize>,

    record_ids: Vec<RecordId>,
    timestamps_ns: Vec<Option<i64>>,
    log_event_indices: Vec<Option<i64>>,
    json: JsonRecordBuffer,
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;

    use clp_s_query::Query;
    use clp_s_query::QueryOptions;
    use clp_s_resources::CancellationToken;
    use clp_s_table::ColumnIndex;
    use clp_s_table::ColumnSet;

    use crate::Archive;
    use crate::ArchiveId;
    use crate::ArchiveLocation;
    use crate::ExecutionConfig;
    use crate::OutputRequirements;
    use crate::ReaderContext;
    use crate::ResultOrder;
    use crate::ScanRequest;
    use crate::ScanStats;

    const WINDOW_NUM_ROWS: u32 = 256;

    const ORDERS: [ResultOrder; 2] = [
        ResultOrder::Scan,
        ResultOrder::LatestFirst {
            limit: NonZeroU32::new(10).expect("the limit is non-zero"),
        },
    ];

    /// # Returns
    ///
    /// The path of the fixture archive `name`.
    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/archives")
            .join(name)
    }

    /// # Returns
    ///
    /// The fixture archive `name` opened in a context with windows of 256 rows, chunks of 4 KiB and
    /// a memory budget of `memory_budget_size` bytes, on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`crate::ReaderContextBuilder::build`]'s return values on failure.
    /// * Forwards [`Archive::open`]'s return values on failure.
    fn open(name: &str, memory_budget_size: Option<u64>) -> anyhow::Result<Archive> {
        let config = ExecutionConfig {
            batch_num_rows: NonZeroU32::new(WINDOW_NUM_ROWS).expect("the window size is non-zero"),
            stream_chunk_size: 4096,
            ..ExecutionConfig::default()
        };
        let context = ReaderContext::builder()
            .config(config)
            .memory_budget_size(memory_budget_size)
            .build()?;
        Ok(Archive::open(
            context,
            ArchiveId::from(name),
            ArchiveLocation::File(fixture(name)),
        )?)
    }

    /// Scans `archive` for `kql`.
    ///
    /// # Returns
    ///
    /// The JSON of the selected records (none without JSON outputs) and the statistics of the
    /// scan on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`Query::from_kql`]'s return values on failure.
    /// * Forwards [`crate::ScanRequestBuilder::build`]'s return values on failure.
    /// * Forwards [`Archive::scan`]'s return values on failure.
    /// * Forwards [`super::Scan::next_batch`]'s return values on failure.
    fn scan(
        archive: &Archive,
        kql: &str,
        outputs: OutputRequirements,
        order: ResultOrder,
    ) -> anyhow::Result<(Vec<String>, ScanStats)> {
        let request = ScanRequest::builder()
            .query(Query::from_kql(kql, &QueryOptions::default())?)
            .outputs(outputs)
            .order(order)
            .build()?;
        let mut scan = archive.scan(Arc::new(request), CancellationToken::new())?;
        let mut records = Vec::new();
        while let Some(batch) = scan.next_batch()? {
            if let Some(json) = batch.json() {
                for index in 0..batch.num_records() {
                    let record = json.record(index).expect("every record is rendered");
                    records.push(String::from_utf8(record.to_vec())?);
                }
            }
        }
        Ok((records, scan.stats()))
    }

    /// # Returns
    ///
    /// The JSON of the records of the fixture archive `name` whose integer `key` is `value`, found
    /// by a scan that decodes every table in full, on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`open`]'s return values on failure.
    /// * Forwards [`scan`]'s return values on failure.
    fn records_with(name: &str, key: &str, value: i64) -> anyhow::Result<Vec<String>> {
        let (records, _) = scan(
            &open(name, None)?,
            "*",
            OutputRequirements::json(),
            ResultOrder::Scan,
        )?;
        let field = format!("\"{key}\":{value},");
        Ok(records
            .into_iter()
            .filter(|record| record.contains(&field))
            .collect())
    }

    #[test]
    fn tables_without_a_hit_reserve_only_the_bytes_of_their_filter_columns() -> anyhow::Result<()> {
        const NAME: &str = "logs.ts-tables4k.clps";
        let largest_table_size = open(NAME, None)?
            .tables()
            .iter()
            .map(|info| info.uncompressed_size)
            .max()
            .expect("the archive has tables");
        let archive = open(NAME, Some(largest_table_size - 1))?;
        let num_rows: u64 = archive
            .tables()
            .iter()
            .map(|info| u64::from(info.num_rows))
            .sum();
        let cases = ORDERS
            .map(|order| (order, OutputRequirements::json()))
            .into_iter()
            .chain([(ResultOrder::Scan, OutputRequirements::none())]);
        for (order, outputs) in cases {
            let (records, stats) = scan(&archive, "latency_ms: -1", outputs, order)?;
            assert_eq!(records, Vec::<String>::new(), "{order:?} {outputs:?}");
            assert_eq!(stats.num_records_selected, 0, "{order:?} {outputs:?}");
            assert_eq!(stats.num_rows_scanned, num_rows, "{order:?} {outputs:?}");
        }
        Ok(())
    }

    #[test]
    fn a_selected_row_restarts_a_retained_decode_and_resumes_its_scan() -> anyhow::Result<()> {
        const NAME: &str = "logs.ts-tables4k.clps";
        const SEQ_VALUE_SIZE: u64 = 8;
        let archive = open(NAME, None)?;
        let hit_table = archive.tables()[0];
        let (all_records, _) = scan(&archive, "*", OutputRequirements::json(), ResultOrder::Scan)?;
        let num_streamed_rows = WINDOW_NUM_ROWS * super::NUM_STREAMED_WINDOWS;
        for seq in [2, 2000] {
            let expected = records_with(NAME, "seq", seq)?;
            assert_eq!(expected.len(), 1);
            let hit_row = all_records
                .iter()
                .position(|record| *record == expected[0])
                .and_then(|row| u32::try_from(row).ok())
                .filter(|row| *row < hit_table.num_rows)
                .expect("the hit is a row of the first table");
            let num_decoded_rows =
                ((hit_row / num_streamed_rows + 1) * num_streamed_rows).min(hit_table.num_rows);
            assert!(num_decoded_rows < hit_table.num_rows, "{seq}");
            for order in ORDERS {
                let (_, without_hit) =
                    scan(&archive, "seq: -1", OutputRequirements::json(), order)?;
                let (records, with_hit) = scan(
                    &archive,
                    &format!("seq: {seq}"),
                    OutputRequirements::json(),
                    order,
                )?;
                assert_eq!(records, expected, "{order:?} {seq}");
                assert_eq!(
                    with_hit.num_decoded_bytes + u64::from(hit_table.num_rows) * SEQ_VALUE_SIZE,
                    without_hit.num_decoded_bytes
                        + hit_table.uncompressed_size
                        + u64::from(num_decoded_rows) * SEQ_VALUE_SIZE,
                    "{order:?} {seq}: the stream is decoded through the windows of the hit, then \
                     again from its start"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn earlier_tables_of_a_stream_are_kept_whole_beside_the_filter_columns_of_its_last_table()
    -> anyhow::Result<()> {
        const NAME: &str = "logs.ts.clps";
        let last_table = *open(NAME, None)?
            .tables()
            .last()
            .expect("the archive has tables");
        let stream_size = last_table.stream_offset + last_table.uncompressed_size;
        let archive = open(NAME, Some(stream_size - 1))?;
        assert!(
            archive
                .tables()
                .iter()
                .all(|info| info.stream_id == last_table.stream_id),
            "the archive has one stream"
        );
        for order in ORDERS {
            let (_, without_hit) = scan(&archive, "seq: -1", OutputRequirements::json(), order)?;
            for seq in [2, 153] {
                let (records, stats) = scan(
                    &archive,
                    &format!("seq: {seq}"),
                    OutputRequirements::json(),
                    order,
                )?;
                assert_eq!(records, records_with(NAME, "seq", seq)?, "{order:?} {seq}");
                assert_eq!(records.len(), 1, "{order:?} {seq}");
                assert_eq!(
                    stats.num_decoded_bytes, without_hit.num_decoded_bytes,
                    "{order:?} {seq}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_selected_row_in_the_last_table_of_a_stream_decodes_the_stream_again() -> anyhow::Result<()>
    {
        const NAME: &str = "logs.ts.clps";
        const SEQ: i64 = 1071;
        let last_table = *open(NAME, None)?
            .tables()
            .last()
            .expect("the archive has tables");
        let archive = open(
            NAME,
            Some(last_table.stream_offset + last_table.uncompressed_size),
        )?;
        let expected = records_with(NAME, "seq", SEQ)?;
        assert_eq!(expected.len(), 1);
        for order in ORDERS {
            let (_, without_hit) = scan(&archive, "seq: -1", OutputRequirements::json(), order)?;
            let (records, with_hit) = scan(
                &archive,
                &format!("seq: {SEQ}"),
                OutputRequirements::json(),
                order,
            )?;
            assert_eq!(records, expected, "{order:?}");
            assert_eq!(
                with_hit.num_decoded_bytes - without_hit.num_decoded_bytes,
                last_table.stream_offset + last_table.uncompressed_size,
                "{order:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn retained_filter_columns_without_one_value_per_row_are_loaded_whole() -> anyhow::Result<()> {
        const NAME: &str = "floats.default.clps";
        let last_table = *open(NAME, None)?
            .tables()
            .last()
            .expect("the archive has tables");
        let stream_size = last_table.stream_offset + last_table.uncompressed_size;
        let below_stream = open(NAME, Some(stream_size - 1))?;
        let stream = open(NAME, Some(stream_size))?;
        assert!(
            below_stream
                .tables()
                .iter()
                .all(|info| info.stream_id == last_table.stream_id),
            "the archive has one stream"
        );
        let mut earlier_hits = records_with(NAME, "id", 0)?;
        earlier_hits.extend(records_with(NAME, "id", 1)?);
        let last_hit = records_with(NAME, "id", 35)?;
        assert_eq!((earlier_hits.len(), last_hit.len()), (2, 1));
        for order in ORDERS {
            let cases = [
                (&below_stream, "f: -1", Vec::new()),
                (&below_stream, "f: 1.5", earlier_hits.clone()),
                (&stream, "f: 4.75", last_hit.clone()),
            ];
            for (archive, kql, expected) in cases {
                let (records, _) = scan(archive, kql, OutputRequirements::json(), order)?;
                assert_eq!(records, expected, "{order:?} {kql}");
            }
        }
        Ok(())
    }

    #[test]
    fn retained_decodes_keep_only_fixed_width_columns_under_half_of_their_bytes()
    -> anyhow::Result<()> {
        let plan = |name: &str, table: usize, columns: &[u32]| -> anyhow::Result<_> {
            let archive = open(name, None)?;
            let info = archive.tables()[table];
            let layout = archive.archive_tables().layout(info.ordinal)?;
            let mut set = ColumnSet::empty(layout.num_columns());
            for column in columns {
                set.insert(ColumnIndex::new(*column));
            }
            let planned = super::RetainedColumns::plan(&info, &layout, &set)?;
            Ok((
                info,
                planned.map(|retained| {
                    (
                        retained.ranges,
                        retained.size,
                        retained.end,
                        retained
                            .streamed
                            .map(|streamed| (streamed.begin, streamed.value_size)),
                    )
                }),
            ))
        };

        let (info, planned) = plan("logs.ts.clps", 0, &[2])?;
        let num_rows = u64::from(info.num_rows);
        assert_eq!(
            planned,
            Some((
                std::iter::once(24 * num_rows..32 * num_rows).collect::<Vec<_>>(),
                8 * num_rows,
                32 * num_rows,
                Some((24 * num_rows, 8))
            ))
        );

        let (info, planned) = plan("logs.ts.clps", 1, &[0, 5])?;
        let (table_begin, num_rows) = (info.stream_offset, u64::from(info.num_rows));
        assert!(0 < table_begin);
        assert_eq!(
            planned,
            Some((
                vec![
                    0..table_begin + 8 * num_rows,
                    table_begin + 48 * num_rows..table_begin + 56 * num_rows
                ],
                table_begin + 16 * num_rows,
                table_begin + 56 * num_rows,
                Some((table_begin + 48 * num_rows, 8))
            ))
        );

        let (info, planned) = plan("floats.default.clps", 2, &[2])?;
        let (table_begin, num_rows) = (info.stream_offset, u64::from(info.num_rows));
        assert_eq!(
            planned,
            Some((
                vec![
                    0..table_begin,
                    table_begin + 16 * num_rows..table_begin + 26 * num_rows
                ],
                table_begin + 10 * num_rows,
                table_begin + 26 * num_rows,
                None
            ))
        );

        for (table, columns) in [(0, &[1][..]), (0, &[0, 2][..]), (1, &[7][..])] {
            assert_eq!(
                plan("logs.ts.clps", table, columns)?.1,
                None,
                "table {table} {columns:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn scans_load_the_output_dictionaries_only_once_a_row_is_selected() -> anyhow::Result<()> {
        for order in ORDERS {
            for (kql, num_expected_records) in [("seq: -1", 0), ("seq: 1", 1)] {
                let archive = open("logs.ts.clps", None)?;
                let (records, stats) = scan(&archive, kql, OutputRequirements::json(), order)?;
                assert_eq!(records.len(), num_expected_records, "{kql} {order:?}");
                assert!(0 < stats.num_rows_scanned, "{kql} {order:?}");
                let dictionaries = archive.storage().dictionaries();
                let is_loaded = 0 < num_expected_records;
                assert_eq!(
                    dictionaries.variable.get().is_some(),
                    is_loaded,
                    "{kql} {order:?}"
                );
                assert_eq!(
                    dictionaries.logtype.get().is_some(),
                    is_loaded,
                    "{kql} {order:?}"
                );
            }
        }
        Ok(())
    }
}
