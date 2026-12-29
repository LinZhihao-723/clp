//! The maps that a task contributes to aggregators. Spider will have the same type and functions;
//! until then, this has their interface.

use std::collections::HashMap;

use sha2::Digest;
use sha2::Sha256;
use spider_core::task::AggregatorId;
use spider_tdl::TaskContext;

/// Keys of this length or more are shortened.
const MAX_KEY_LENGTH: usize = 1000;

/// An error building or handing in a map.
#[derive(Debug, thiserror::Error)]
pub enum MapError {
    #[error("NUMERIC_OVERFLOW: the absolute values of a map don't fit into a 64-bit integer")]
    Overflow,

    #[error("this version of Spider doesn't have aggregators of maps")]
    NotAvailable,
}

/// Numbers by key. The numbers of equal keys are added up.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AggregatorMap {
    pairs: HashMap<Vec<u8>, i64>,
}

impl AggregatorMap {
    /// Adds `number` to the number of `key`, which is 0 at first.
    ///
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`MapError::Overflow`] if the number of the key leaves the range of [`i64`].
    pub fn add(&mut self, key: &[u8], number: i64) -> Result<(), MapError> {
        let shortened;
        let key = if key.len() < MAX_KEY_LENGTH {
            key
        } else {
            shortened = shorten(key);
            &shortened
        };
        let sum = if let Some(sum) = self.pairs.get_mut(key) {
            sum
        } else {
            self.pairs.entry(key.to_vec()).or_insert(0)
        };
        *sum = sum.checked_add(number).ok_or(MapError::Overflow)?;
        Ok(())
    }

    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`MapError::Overflow`] if the sum of the absolute values is 2^63 or more.
    pub fn check_total(&self) -> Result<(), MapError> {
        self.pairs
            .values()
            .try_fold(0_u64, |total, number| {
                total.checked_add(number.unsigned_abs())
            })
            .filter(|total| i64::try_from(*total).is_ok())
            .map(|_| ())
            .ok_or(MapError::Overflow)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], i64)> {
        self.pairs
            .iter()
            .map(|(key, number)| (key.as_slice(), *number))
    }
}

/// Takes the maps of a task.
pub trait MapSink {
    /// # Errors
    ///
    /// ## Returned directly
    ///
    /// * [`MapError`] if the map can't be handed in.
    fn set_aggregator_map(&self, id: AggregatorId, map: AggregatorMap) -> Result<(), MapError>;
}

impl MapSink for TaskContext {
    fn set_aggregator_map(&self, _id: AggregatorId, _map: AggregatorMap) -> Result<(), MapError> {
        Err(MapError::NotAvailable)
    }
}

/// Appends the part of a key for one of its values, so that the keys have the order of their values
/// and can be split into them.
pub fn append_key_part(key: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        None => key.extend_from_slice(&[0, 0]),
        Some(value) => {
            for byte in value {
                key.push(*byte);
                if 0 == *byte {
                    key.push(0xff);
                }
            }
        }
    }
    key.extend_from_slice(&[0, 1]);
}

/// # Returns
///
/// The start of `key` with a hash of all of it.
fn shorten(key: &[u8]) -> Vec<u8> {
    let hash = Sha256::digest(key);
    [&key[..MAX_KEY_LENGTH - hash.len()], &hash].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_keep_the_order_and_the_borders_of_their_values() {
        let key = |values: &[Option<&[u8]>]| {
            let mut key = Vec::new();
            for value in values {
                append_key_part(&mut key, *value);
            }
            key
        };
        assert_eq!(
            key(&[None, Some(b""), Some(b"a\0b")]),
            b"\0\0\0\x01\0\x01a\0\xffb\0\x01"
        );

        let values: [Option<&[u8]>; 9] = [
            None,
            Some(b""),
            Some(b"\0"),
            Some(b"\0\0"),
            Some(b"\0\x01"),
            Some(b"\x01"),
            Some(b"a"),
            Some(b"a\0"),
            Some(b"ab"),
        ];
        let rows: Vec<_> = values
            .iter()
            .flat_map(|first| values.iter().map(move |second| [*first, *second]))
            .collect();
        let keys: Vec<_> = rows.iter().map(|row| key(row)).collect();
        assert!(rows.is_sorted_by(|left, right| left < right));
        assert!(keys.is_sorted_by(|left, right| left < right));
    }

    #[test]
    fn numbers_are_added_up_unless_they_overflow() -> anyhow::Result<()> {
        let mut map = AggregatorMap::default();
        let long = [b'x'; MAX_KEY_LENGTH];
        for (key, number) in [
            (b"a".as_slice(), 5),
            (b"b", 0),
            (b"a", -7),
            (&long, 1),
            (&long, 2),
            (&long[1..], 4),
        ] {
            map.add(key, number)?;
        }
        let mut pairs: Vec<_> = map.iter().collect();
        pairs.sort_unstable();
        let shortened = shorten(&long);
        assert_eq!(shortened.len(), MAX_KEY_LENGTH);
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[..2], [(b"a".as_slice(), -2), (b"b", 0)]);
        assert!(pairs.contains(&(&shortened, 3)));
        assert!(pairs.contains(&(&long[1..], 4)));

        map.add(b"c", i64::MAX - 10)?;
        assert!(map.check_total().is_ok());
        map.add(b"d", -2)?;
        map.check_total()
            .expect_err("the absolute values are 2^63 in total");
        map.add(b"c", 11)
            .expect_err("the number is outside of the range");
        Ok(())
    }
}
