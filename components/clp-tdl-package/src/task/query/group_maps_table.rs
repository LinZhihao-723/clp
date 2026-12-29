//! The table in the CLP database for the maps of archives that no aggregator combines.

use std::fmt::Write;

use anyhow::Context;
use clp_rust_utils::archive::ArchiveUuid;
use clp_rust_utils::task_io::query::grouping::GROUP_MAPS_TABLE_NAME;
use spider_core::types::id::JobId;
use sqlx::MySqlPool;

use crate::aggregator_map::AggregatorMap;

/// Writes the maps of an archive in the order of their keys, over those of an earlier try.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * [`sqlx::Pool::begin_with`]'s errors.
/// * [`sqlx::raw_sql`]'s errors when it's executed.
/// * [`sqlx::Transaction::commit`]'s errors.
pub async fn write_maps(
    pool: &MySqlPool,
    job_id: JobId,
    archive_uuid: ArchiveUuid,
    maps: &[AggregatorMap],
) -> anyhow::Result<()> {
    let mut transaction = pool
        .begin_with("SET TRANSACTION ISOLATION LEVEL READ COMMITTED; START TRANSACTION")
        .await
        .context("failed to begin a transaction")?;
    for (map_index, map) in maps.iter().enumerate() {
        for statement in create_statements(job_id, archive_uuid, map_index, map) {
            sqlx::raw_sql(&statement)
                .execute(&mut *transaction)
                .await
                .context("failed to write a map into the CLP database")?;
        }
    }
    transaction
        .commit()
        .await
        .context("failed to commit the maps to the CLP database")
}

/// # Returns
///
/// The statements that write a map, none of them much longer than [`MAX_VALUES_LENGTH`].
///
/// # Panics
///
/// Panics if writing to a string fails (should be unreachable).
fn create_statements(
    job_id: JobId,
    archive_uuid: ArchiveUuid,
    map_index: usize,
    map: &AggregatorMap,
) -> Vec<String> {
    let mut pairs: Vec<_> = map.iter().collect();
    pairs.sort_unstable();
    let head = format!(
        "INSERT INTO `{GROUP_MAPS_TABLE_NAME}` (`spider_id`, `map_index`, `key`, `archive_uuid`, \
         `number`) VALUES "
    );
    let archive_uuid = to_hex(archive_uuid.as_bytes());
    let mut statements: Vec<String> = Vec::new();
    let mut values = String::new();
    let mut finish = |values: &mut String| {
        if !values.is_empty() {
            statements.push(format!(
                "{head}{values} ON DUPLICATE KEY UPDATE `number` = VALUES(`number`)"
            ));
            values.clear();
        }
    };
    for (key, number) in pairs {
        if MAX_VALUES_LENGTH < values.len() {
            finish(&mut values);
        }
        let separator = if values.is_empty() { "" } else { "," };
        write!(
            values,
            "{separator}({},{map_index},x'{}',x'{archive_uuid}',{number})",
            job_id.get(),
            to_hex(key)
        )
        .expect("a string accepts any text");
    }
    finish(&mut values);
    statements
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";

    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .map(|digit| char::from(DIGITS[usize::from(digit)]))
        .collect()
}

/// The server's `max_allowed_packet` is 16 MiB by default.
const MAX_VALUES_LENGTH: usize = 1 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_have_every_pair_once_in_the_order_of_the_keys() -> anyhow::Result<()> {
        let archive_uuid = ArchiveUuid::from_bytes([0xa1; 16]);
        let create = |map: &AggregatorMap| create_statements(JobId::from(7), archive_uuid, 2, map);
        let mut map = AggregatorMap::default();
        assert_eq!(create(&map), <[String; 0]>::default());
        for (key, number) in [(b"'\0".as_slice(), i64::MIN), (b"", 0), (b"\xff", 3)] {
            map.add(key, number)?;
        }
        let uuid = "a1".repeat(16);
        assert_eq!(
            create(&map),
            [format!(
                "INSERT INTO `group_maps` (`spider_id`, `map_index`, `key`, `archive_uuid`, \
                 `number`) VALUES \
                 (7,2,x'',x'{uuid}',0),(7,2,x'2700',x'{uuid}',-9223372036854775808),(7,2,x'ff',x'\
                 {uuid}',3) ON DUPLICATE KEY UPDATE `number` = VALUES(`number`)"
            )]
        );

        let mut map = AggregatorMap::default();
        for index in 0..100_000_u32 {
            map.add(&index.to_be_bytes(), i64::from(index))?;
        }
        let statements = create(&map);
        assert!(4 < statements.len());
        assert!(
            statements
                .iter()
                .all(|statement| MAX_VALUES_LENGTH + 4096 > statement.len())
        );
        let keys: Vec<_> = statements
            .iter()
            .flat_map(|statement| statement.split("(7,2,x'").skip(1))
            .map(|row| u32::from_str_radix(&row[..8], 16))
            .collect::<Result<_, _>>()?;
        assert!(keys.into_iter().eq(0..100_000));
        Ok(())
    }
}
