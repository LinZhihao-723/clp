//! The maps that a task contributes to aggregators, and their keys.

pub use spider_core::task::AggregatorMap;
pub use spider_core::task::AggregatorMapError;

/// # Errors
///
/// ## Returned directly
///
/// * [`AggregatorMapError::Overflow`] if the sum of the absolute values is 2^63 or more.
pub fn check_total(map: &AggregatorMap) -> Result<(), AggregatorMapError> {
    map.iter()
        .try_fold(0_u64, |total, (_, number)| {
            total.checked_add(number.unsigned_abs())
        })
        .filter(|total| i64::try_from(*total).is_ok())
        .map(|_| ())
        .ok_or(AggregatorMapError::Overflow)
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

#[cfg(test)]
mod tests {
    use spider_core::task::aggregator_map::MAX_KEY;
    use spider_core::task::aggregator_map::columns;
    use spider_core::task::aggregator_map::shorten;

    use super::*;

    #[test]
    fn keys_keep_the_order_and_the_borders_of_their_values() {
        let key = |values: &[Option<&[u8]>]| {
            let mut key = Vec::new();
            for value in values {
                append_key_part(&mut key, *value);
            }
            assert_eq!(key, columns(values));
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
        let long = [b'x'; MAX_KEY];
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
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[..2], [(b"a".as_slice(), -2), (b"b", 0)]);
        let shortened = shorten(&long);
        assert_eq!(shortened.len(), MAX_KEY);
        assert!(pairs.contains(&(&shortened, 3)));
        assert!(pairs.contains(&(&long[1..], 4)));

        map.add(b"c", i64::MAX - 10)?;
        assert!(check_total(&map).is_ok());
        map.add(b"d", -2)?;
        check_total(&map).expect_err("the absolute values are 2^63 in total");
        map.add(b"c", 11)
            .expect_err("the number is outside of the range");
        Ok(())
    }
}
