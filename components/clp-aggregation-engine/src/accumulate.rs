//! Adding up and comparing values by the rules of Presto.

/// A sum of integers left the range of [`i64`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("a sum is outside the range of a 64-bit integer")]
pub struct SumOverflow;

/// Adds `values`, of which there are `num_values`, to `sum` in their order.
///
/// # Type Parameters
///
/// * `Values` - The type of the iterator over the values.
///
/// # Returns
///
/// The new sum on success.
///
/// # Errors
///
/// ## Returned directly
///
/// * [`SumOverflow`] if the sum leaves the range of [`i64`] on the way.
pub fn add_integers<Values: Iterator<Item = i64> + Clone>(
    sum: i64,
    values: Values,
    num_values: usize,
) -> Result<i64, SumOverflow> {
    // The magnitude of each value is at most `magnitude_bits + 1`.
    let (wrapped_sum, magnitude_bits) =
        values
            .clone()
            .fold((sum, 0_i64), |(wrapped_sum, magnitude_bits), value| {
                (
                    wrapped_sum.wrapping_add(value),
                    magnitude_bits | (value ^ (value >> (i64::BITS - 1))),
                )
            });
    let max_magnitude = u128::from(magnitude_bits.unsigned_abs()) + 1;
    let max_sum = u128::from(sum.unsigned_abs()) + max_magnitude * num_values as u128;
    if max_sum <= u128::from(i64::MAX.unsigned_abs()) {
        return Ok(wrapped_sum);
    }
    values
        .into_iter()
        .try_fold(sum, i64::checked_add)
        .ok_or(SumOverflow)
}

/// # Returns
///
/// `sum` plus `values`, added in their order.
pub fn add_floats(sum: f64, values: &[f64]) -> f64 {
    values.iter().fold(sum, |sum, value| sum + value)
}

/// # Returns
///
/// The first of the smallest numbers among `min` and `values`, where NaN is the largest number.
pub fn min_float(min: f64, values: &[f64]) -> f64 {
    values.iter().fold(min, |min, &value| {
        if value < min || (min.is_nan() && !value.is_nan()) {
            value
        } else {
            min
        }
    })
}

/// # Returns
///
/// The first of the largest numbers among `max` and `values`, where NaN is the largest number.
pub fn max_float(max: f64, values: &[f64]) -> f64 {
    values.iter().fold(max, |max, &value| {
        if value > max || (value.is_nan() && !max.is_nan()) {
            value
        } else {
            max
        }
    })
}
