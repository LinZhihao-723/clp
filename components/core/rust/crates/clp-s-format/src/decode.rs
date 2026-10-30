//! Decoding of packed streams and sections into pooled buffers.

use std::ops::Range;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use clp_s_resources::PooledBuffer;
use clp_s_resources::ResourceError;
use clp_s_resources::StreamBuffer;
use zstd_safe::DCtx;
use zstd_safe::DParameter;
use zstd_safe::InBuffer;
use zstd_safe::OutBuffer;
use zstd_safe::ResetDirective;
use zstd_safe::WriteBuf;

use crate::CorruptionReason;
use crate::FormatError;
use crate::FormatLocation;
use crate::ReaderLimits;
use crate::SharedBytes;
use crate::StreamRead;
use crate::TableInfo;

/// Per-worker zstd state, reused across streams and archives.
///
/// Packed streams are sized exactly from the table metadata; sections, whose frames store no
/// content size, are sized by `ZSTD_decompressBound` under [`ReaderLimits`].
pub struct StreamDecoder {
    context: DCtx<'static>,

    /// The session whose frame the context is decoding; 0 when none is.
    session_id: u64,

    /// Where sessions that keep only some byte ranges decode the bytes they drop; empty until
    /// the first such session begins.
    ring: Vec<u8>,
}

impl StreamDecoder {
    /// The size of the ring, small enough to stay in a core's L2 cache.
    const RING_SIZE: usize = 256 * 1024;

    /// Factory function.
    ///
    /// # Returns
    ///
    /// A new decoder on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::ZstdContextAllocationFailed`] if zstd cannot allocate its context.
    pub fn new() -> Result<Self, FormatError> {
        let context = DCtx::try_create().ok_or(FormatError::ZstdContextAllocationFailed)?;
        Ok(Self {
            context,
            session_id: 0,
            ring: Vec::new(),
        })
    }

    /// Decodes a memory-resident frame single-shot into `buffer`, up to
    /// `read.decoded_prefix_size`.
    ///
    /// # Returns
    ///
    /// The decoded prefix on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the frame is malformed, does not fill its range exactly, or
    ///   decodes to a size other than the planned one.
    /// * [`FormatError::LimitExceeded`] if the planned size exceeds the capacity of `buffer`.
    pub fn decode_resident(
        &mut self,
        frame: &[u8],
        read: &StreamRead,
        mut buffer: PooledBuffer,
    ) -> Result<SharedBytes, FormatError> {
        let plan = DecodePlan::new(read)?;
        prepare_buffer(
            &mut buffer,
            "planned stream prefix",
            read.decoded_prefix_size,
        )?;
        let location = plan.location;
        let corrupt = |reason| FormatError::corrupt(location, reason);
        if 0 == plan.prefix_size {
            return Ok(buffer.freeze().into_shared_bytes());
        }
        let compressed_size = zstd_safe::find_frame_compressed_size(frame)
            .map_err(|code| corrupt(zstd_reason(code)))?;
        if compressed_size != frame.len() {
            return Err(corrupt(CorruptionReason::FrameSizeMismatch));
        }

        self.session_id = 0;
        let mut output = PrefixBuffer::new(buffer.as_mut_vec(), plan.prefix_size);
        let decoded_size = if plan.is_full_stream {
            self.context
                .decompress(&mut output, frame)
                .map_err(|code| corrupt(zstd_reason(code)))?
        } else {
            self.reset(false)
                .map_err(|code| corrupt(zstd_reason(code)))?;
            let mut out_buffer = OutBuffer::around(&mut output);
            let mut in_buffer = InBuffer::around(frame);
            loop {
                let positions = (in_buffer.pos(), out_buffer.pos());
                let hint = self
                    .context
                    .decompress_stream(&mut out_buffer, &mut in_buffer)
                    .map_err(|code| corrupt(zstd_reason(code)))?;
                let is_stalled = positions == (in_buffer.pos(), out_buffer.pos());
                if out_buffer.pos() == plan.prefix_size || 0 == hint || is_stalled {
                    break;
                }
            }
            out_buffer.pos()
        };
        if decoded_size != plan.prefix_size {
            return Err(corrupt(CorruptionReason::DecodedSizeMismatch {
                expected_size: plan.prefix_size as u64,
                actual_size: decoded_size as u64,
            }));
        }
        Ok(buffer.freeze().into_shared_bytes())
    }

    /// Starts a stable-output decode of `read` fed with chunks of the compressed frame.
    ///
    /// The session does not borrow the decoder: every call that feeds it takes this decoder,
    /// whose context holds the frame's state until the next session begins.
    ///
    /// # Returns
    ///
    /// The decode session on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::LimitExceeded`] if the planned size exceeds the capacity of `buffer`.
    /// * [`FormatError::Corrupt`] if the zstd context cannot be reset.
    pub fn begin(
        &mut self,
        read: &StreamRead,
        mut buffer: PooledBuffer,
    ) -> Result<StreamDecodeSession, FormatError> {
        let plan = DecodePlan::new(read)?;
        prepare_buffer(
            &mut buffer,
            "planned stream prefix",
            read.decoded_prefix_size,
        )?;
        self.start(plan, buffer, None)
    }

    /// Starts a decode of `read` like [`Self::begin`] that keeps only the decoded bytes of the
    /// stream ranges `retained`, back to back in `buffer`.
    ///
    /// # Returns
    ///
    /// The decode session on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Resource`] if the decoder's ring cannot be allocated.
    /// * Forwards [`DecodePlan::new`]'s return values on failure.
    /// * Forwards [`prepare_buffer`]'s return values on failure.
    /// * Forwards [`Self::start`]'s return values on failure.
    ///
    /// # Panics
    ///
    /// Panics if the ranges of `retained` are not sorted and disjoint, or extend past the planned
    /// prefix.
    pub fn begin_retaining(
        &mut self,
        read: &StreamRead,
        retained: &[Range<u64>],
        mut buffer: PooledBuffer,
    ) -> Result<StreamDecodeSession, FormatError> {
        let plan = DecodePlan::new(read)?;
        let retained = RetainedRanges::new(retained, plan.prefix_size);
        prepare_buffer(&mut buffer, "retained stream bytes", retained.size())?;
        if self.ring.is_empty() {
            let mut ring = Vec::new();
            ring.try_reserve_exact(Self::RING_SIZE).map_err(|_| {
                FormatError::Resource(ResourceError::AllocationFailed {
                    size: Self::RING_SIZE as u64,
                })
            })?;
            ring.resize(Self::RING_SIZE, 0);
            self.ring = ring;
        }
        self.start(plan, buffer, Some(retained))
    }

    /// Decodes a section frame whose decoded size is not stored.
    ///
    /// # Returns
    ///
    /// The decoded section on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the frame is malformed or does not fill `frame` exactly.
    /// * [`FormatError::LimitExceeded`] if the decompression bound exceeds
    ///   [`ReaderLimits::max_section_decoded_size`].
    /// * [`FormatError::Resource`] if the decoded buffer cannot be allocated.
    pub fn decode_section(
        &mut self,
        frame: &[u8],
        location: FormatLocation,
        limits: &ReaderLimits,
    ) -> Result<SharedBytes, FormatError> {
        let corrupt = |reason| FormatError::corrupt(location, reason);
        let compressed_size = zstd_safe::find_frame_compressed_size(frame)
            .map_err(|code| corrupt(zstd_reason(code)))?;
        if compressed_size != frame.len() {
            return Err(corrupt(CorruptionReason::FrameSizeMismatch));
        }
        let bound =
            zstd_safe::decompress_bound(frame).map_err(|code| corrupt(zstd_reason(code)))?;
        FormatError::check_limit(
            "decoded section size",
            bound,
            limits.max_section_decoded_size,
        )?;
        let allocation_error =
            || FormatError::Resource(ResourceError::AllocationFailed { size: bound });
        let capacity = usize::try_from(bound).map_err(|_| allocation_error())?;
        let mut decoded: Vec<u8> = Vec::new();
        decoded
            .try_reserve_exact(capacity)
            .map_err(|_| allocation_error())?;
        self.session_id = 0;
        self.context
            .decompress(&mut PrefixBuffer::new(&mut decoded, capacity), frame)
            .map_err(|code| corrupt(zstd_reason(code)))?;
        Ok(SharedBytes::from(decoded))
    }

    /// Starts a session of `plan` into `buffer`, which keeps only `retained` if given.
    ///
    /// # Returns
    ///
    /// The decode session on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the zstd context cannot be reset.
    fn start(
        &mut self,
        plan: DecodePlan,
        buffer: PooledBuffer,
        retained: Option<RetainedRanges>,
    ) -> Result<StreamDecodeSession, FormatError> {
        static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

        // Stable output requires the buffer to hold the whole frame, so only full decodes use it.
        self.reset(plan.is_full_stream && retained.is_none())
            .map_err(|code| FormatError::corrupt(plan.location, zstd_reason(code)))?;
        self.session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        Ok(StreamDecodeSession {
            session_id: self.session_id,
            owned: Some(buffer),
            shared: None,
            plan,
            retained,
            output_position: 0,
            consumed_size: 0,
            next_input_size: 0,
            is_frame_finished: false,
        })
    }

    /// Resets the context for a new frame.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`DCtx::reset`]'s return values on failure.
    /// * Forwards [`DCtx::set_parameter`]'s return values on failure.
    fn reset(&mut self, is_output_stable: bool) -> Result<(), zstd_safe::ErrorCode> {
        self.context.reset(ResetDirective::SessionOnly)?;
        self.context
            .set_parameter(DParameter::StableOutBuffer(is_output_stable))?;
        Ok(())
    }
}

impl std::fmt::Debug for StreamDecoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StreamDecoder")
            .finish_non_exhaustive()
    }
}

/// An in-progress decode of one planned stream into one pooled buffer.
///
/// The buffer holds every decoded byte, or, for a session begun by
/// [`StreamDecoder::begin_retaining`], only the bytes of its retained ranges. The session can stop
/// at intermediate targets, lend out its decoded bytes through [`Self::share`], and continue once
/// [`Self::try_reclaim`] takes the buffer back, or, if it keeps only some byte ranges, in a new
/// buffer through [`Self::continue_in`].
#[derive(Debug)]
pub struct StreamDecodeSession {
    session_id: u64,

    /// The buffer while it is writable; `None` while `shared` holds it.
    owned: Option<PooledBuffer>,

    /// The frozen buffer, from [`Self::share`] until [`Self::try_reclaim`] succeeds.
    shared: Option<StreamBuffer>,

    plan: DecodePlan,

    /// The byte ranges the session keeps, or `None` if it keeps every decoded byte.
    retained: Option<RetainedRanges>,

    /// The number of leading bytes of the stream decoded, whether kept or not.
    output_position: usize,

    /// The number of compressed bytes zstd consumed.
    consumed_size: u64,

    /// zstd's hint for the size of the next input, which completes the next block.
    next_input_size: usize,

    is_frame_finished: bool,
}

impl StreamDecodeSession {
    /// Feeds the next chunk of the compressed frame.
    ///
    /// # Returns
    ///
    /// Whether the planned prefix has been fully decoded, on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if a chunk follows the end of the frame.
    /// * Forwards [`Self::decode_until`]'s return values on failure.
    ///
    /// # Panics
    ///
    /// Panics if `decoder` is not decoding this session, or if the buffer is shared or released.
    pub fn push_chunk(
        &mut self,
        decoder: &mut StreamDecoder,
        chunk: &[u8],
    ) -> Result<bool, FormatError> {
        if self.is_done() {
            return Ok(true);
        }
        if self.is_frame_finished {
            return Err(FormatError::corrupt(
                self.plan.location,
                CorruptionReason::FrameSizeMismatch,
            ));
        }
        self.decode_until(decoder, chunk, self.plan.prefix_size as u64)?;
        Ok(self.is_done())
    }

    /// Feeds `chunk`, the continuation of the compressed frame, until the first `target_size`
    /// bytes of the stream are decoded; a target equal to the planned prefix of a whole stream
    /// also waits for the end of the frame.
    ///
    /// A session that keeps every decoded byte may run past an intermediate target by up to one
    /// block; one that keeps only some byte ranges stops exactly at it.
    ///
    /// # Returns
    ///
    /// The number of leading bytes of `chunk` consumed on success; the rest must be fed again to
    /// decode further.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the frame is malformed, is followed by more bytes, decodes
    ///   past the stream size, or ends before the planned prefix.
    ///
    /// # Panics
    ///
    /// Panics if `decoder` is not decoding this session, if the buffer is shared or released, or if
    /// `target_size` exceeds the planned prefix.
    pub fn decode_until(
        &mut self,
        decoder: &mut StreamDecoder,
        chunk: &[u8],
        target_size: u64,
    ) -> Result<usize, FormatError> {
        assert_eq!(
            decoder.session_id, self.session_id,
            "the decoder is not decoding this session"
        );
        let plan = self.plan;
        let target = usize::try_from(target_size)
            .ok()
            .filter(|target| *target <= plan.prefix_size)
            .expect("the target must not exceed the planned prefix");
        if self.has_decoded(target_size) {
            return Ok(0);
        }
        let consumed = if self.retained.is_some() {
            self.decode_retained(decoder, chunk, target)?
        } else {
            self.decode_in_place(decoder, chunk, target)?
        };
        self.consumed_size += consumed as u64;
        let corrupt = |reason| FormatError::corrupt(plan.location, reason);
        if self.consumed_size > plan.compressed_size {
            return Err(corrupt(CorruptionReason::FrameSizeMismatch));
        }
        if self.is_frame_finished && self.output_position < plan.prefix_size {
            return Err(corrupt(CorruptionReason::DecodedSizeMismatch {
                expected_size: plan.prefix_size as u64,
                actual_size: self.output_position as u64,
            }));
        }
        Ok(consumed)
    }

    /// # Returns
    ///
    /// Whether the first `target_size` bytes of the stream are decoded; for the planned prefix of
    /// a whole stream, also whether the frame has ended.
    #[must_use]
    pub const fn has_decoded(&self, target_size: u64) -> bool {
        if target_size < self.plan.prefix_size as u64 {
            self.output_position as u64 >= target_size
        } else {
            self.is_done()
        }
    }

    /// # Returns
    ///
    /// The number of leading bytes of the stream decoded so far, whether kept or not.
    #[must_use]
    pub const fn decoded_size(&self) -> u64 {
        self.output_position as u64
    }

    /// # Returns
    ///
    /// The bytes decoded so far; for a session begun by [`StreamDecoder::begin_retaining`], the
    /// bytes of the retained ranges decoded so far, back to back.
    #[must_use]
    pub fn decoded(&self) -> &[u8] {
        match (&self.owned, &self.shared) {
            (Some(buffer), _) => buffer.as_bytes(),
            (None, Some(shared)) => shared.as_bytes(),
            (None, None) => &[],
        }
    }

    /// Freezes the buffer, if it is writable, and shares the bytes decoded so far.
    ///
    /// # Returns
    ///
    /// The decoded bytes.
    pub fn share(&mut self) -> SharedBytes {
        if let Some(buffer) = self.owned.take() {
            self.shared = Some(buffer.freeze());
        }
        self.shared
            .clone()
            .map(StreamBuffer::into_shared_bytes)
            .unwrap_or_default()
    }

    /// Takes the buffer back from [`Self::share`] so decoding can continue in place.
    ///
    /// # Returns
    ///
    /// Whether the buffer is writable: `false` while bytes shared from it are still alive.
    pub fn try_reclaim(&mut self) -> bool {
        let Some(shared) = self.shared.take() else {
            return true;
        };
        match shared.try_into_pooled() {
            Ok(buffer) => {
                self.owned = Some(buffer);
                true
            }
            Err(shared) => {
                self.shared = Some(shared);
                false
            }
        }
    }

    /// Continues the session in `buffer`, after a copy of the bytes it kept so far, and leaves its
    /// current buffer to whoever still shares it.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`prepare_buffer`]'s return values on failure.
    ///
    /// # Panics
    ///
    /// Panics if the session keeps every decoded byte.
    pub fn continue_in(&mut self, mut buffer: PooledBuffer) -> Result<(), FormatError> {
        let retained = self
            .retained
            .as_ref()
            .expect("only a session that keeps some byte ranges can change its buffer");
        prepare_buffer(&mut buffer, "retained stream bytes", retained.size())?;
        buffer.as_mut_vec().extend_from_slice(self.decoded());
        self.owned = Some(buffer);
        self.shared = None;
        Ok(())
    }

    /// Releases the buffer, leaving it to whoever still shares bytes from it; the session holds no
    /// decoded bytes afterwards and can't decode further.
    pub fn release_buffer(&mut self) {
        self.owned = None;
        self.shared = None;
    }

    /// Finishes the session.
    ///
    /// # Returns
    ///
    /// The decoded prefix on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the planned prefix was not fully decoded.
    pub fn finish(mut self) -> Result<SharedBytes, FormatError> {
        if !self.is_done() {
            return Err(FormatError::corrupt(
                self.plan.location,
                CorruptionReason::DecodedSizeMismatch {
                    expected_size: self.plan.prefix_size as u64,
                    actual_size: self.output_position as u64,
                },
            ));
        }
        Ok(self.share())
    }

    /// Feeds `chunk` like [`Self::decode_until`] into the bytes of the buffer past those decoded,
    /// for a session that keeps every decoded byte.
    ///
    /// # Returns
    ///
    /// The number of leading bytes of `chunk` consumed on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the frame is malformed or is followed by more bytes.
    ///
    /// # Panics
    ///
    /// Panics if the buffer is shared or released.
    fn decode_in_place(
        &mut self,
        decoder: &mut StreamDecoder,
        chunk: &[u8],
        target: usize,
    ) -> Result<usize, FormatError> {
        let plan = self.plan;
        let corrupt = |reason| FormatError::corrupt(plan.location, reason);
        let is_intermediate = target < plan.prefix_size;
        // zstd rejects a stable output buffer whose size changes between calls.
        let limit = if plan.is_full_stream {
            plan.prefix_size
        } else {
            target
        };
        let buffer = self
            .owned
            .as_mut()
            .expect("the session's buffer must not be shared or released while decoding");
        let mut output = PrefixBuffer::new(buffer.as_mut_vec(), limit);
        let mut out_buffer = OutBuffer::around_pos(&mut output, self.output_position);
        let mut consumed = 0;
        while consumed < chunk.len() {
            if out_buffer.pos() >= target && (is_intermediate || !plan.is_full_stream) {
                break;
            }
            let feed_end = if plan.is_full_stream && is_intermediate {
                chunk.len().min(consumed + self.next_input_size.max(1))
            } else {
                chunk.len()
            };
            let mut in_buffer = InBuffer::around(&chunk[consumed..feed_end]);
            let output_position = out_buffer.pos();
            let hint = decoder
                .context
                .decompress_stream(&mut out_buffer, &mut in_buffer)
                .map_err(|code| corrupt(zstd_reason(code)))?;
            consumed += in_buffer.pos();
            self.next_input_size = hint;
            if 0 == hint {
                self.is_frame_finished = true;
                if consumed < chunk.len() {
                    return Err(corrupt(CorruptionReason::FrameSizeMismatch));
                }
                break;
            }
            if 0 == in_buffer.pos() && output_position == out_buffer.pos() {
                break;
            }
        }
        self.output_position = out_buffer.pos();
        Ok(consumed)
    }

    /// Feeds `chunk` like [`Self::decode_until`] for a session that keeps only some byte ranges:
    /// the bytes it keeps are decoded into the buffer after those kept so far, the others into
    /// the decoder's ring.
    ///
    /// # Returns
    ///
    /// The number of leading bytes of `chunk` consumed on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the frame is malformed or is followed by more bytes.
    ///
    /// # Panics
    ///
    /// Panics if the buffer is shared or released, or if the session keeps every decoded byte.
    fn decode_retained(
        &mut self,
        decoder: &mut StreamDecoder,
        chunk: &[u8],
        target: usize,
    ) -> Result<usize, FormatError> {
        let plan = self.plan;
        let corrupt = |reason| FormatError::corrupt(plan.location, reason);
        let is_frame_end_awaited = plan.is_full_stream && target == plan.prefix_size;
        let retained = self
            .retained
            .as_mut()
            .expect("the session keeps only some byte ranges");
        let kept = self
            .owned
            .as_mut()
            .expect("the session's buffer must not be shared or released while decoding")
            .as_mut_vec();
        let StreamDecoder { context, ring, .. } = decoder;
        let mut consumed = 0;
        while consumed < chunk.len() && (self.output_position < target || is_frame_end_awaited) {
            let run = retained.run_at(self.output_position);
            let run_size = run.end.min(target) - self.output_position;
            let mut in_buffer = InBuffer::around(&chunk[consumed..]);
            let (num_decoded, hint) = if run.is_kept {
                let num_kept = kept.len();
                let mut output = PrefixBuffer::new(kept, num_kept + run_size);
                let mut out_buffer = OutBuffer::around_pos(&mut output, num_kept);
                let hint = context
                    .decompress_stream(&mut out_buffer, &mut in_buffer)
                    .map_err(|code| corrupt(zstd_reason(code)))?;
                (out_buffer.pos() - num_kept, hint)
            } else {
                let ring_size = run_size.min(ring.len());
                let mut out_buffer = OutBuffer::around(&mut ring[..ring_size]);
                let hint = context
                    .decompress_stream(&mut out_buffer, &mut in_buffer)
                    .map_err(|code| corrupt(zstd_reason(code)))?;
                (out_buffer.pos(), hint)
            };
            consumed += in_buffer.pos();
            self.output_position += num_decoded;
            self.next_input_size = hint;
            if 0 == hint {
                self.is_frame_finished = true;
                if consumed < chunk.len() {
                    return Err(corrupt(CorruptionReason::FrameSizeMismatch));
                }
                break;
            }
            if 0 == in_buffer.pos() && 0 == num_decoded {
                break;
            }
        }
        Ok(consumed)
    }

    /// # Returns
    ///
    /// Whether the planned prefix is decoded, and, for a full-stream decode, the frame has ended.
    const fn is_done(&self) -> bool {
        self.output_position == self.plan.prefix_size
            && (self.is_frame_finished || !self.plan.is_full_stream || 0 == self.plan.prefix_size)
    }
}

/// One ERT's bytes inside a decoded stream: the unit handed to the table layer.
#[derive(Clone, Debug)]
pub struct TableBytes {
    bytes: SharedBytes,
    info: TableInfo,
}

impl TableBytes {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The bytes of table `info` inside `decoded_stream` (a decoded prefix of its stream) on
    /// success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the table does not lie inside `decoded_stream`.
    pub fn new(decoded_stream: &SharedBytes, info: TableInfo) -> Result<Self, FormatError> {
        let range = usize::try_from(info.stream_offset)
            .ok()
            .zip(usize::try_from(info.uncompressed_size).ok())
            .and_then(|(begin, size)| Some(begin..begin.checked_add(size)?))
            .filter(|range| range.end <= decoded_stream.len())
            .ok_or_else(|| {
                FormatError::corrupt(
                    FormatLocation::Table(info.ordinal),
                    CorruptionReason::TableOutsideStream,
                )
            })?;
        Ok(Self {
            bytes: decoded_stream.slice(range),
            info,
        })
    }

    /// Factory function.
    ///
    /// # Returns
    ///
    /// The leading bytes of table `info` inside `decoded_stream`, a decoded prefix of its stream
    /// that may end inside the table, on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the table starts past the end of `decoded_stream`.
    pub fn new_prefix(decoded_stream: &SharedBytes, info: TableInfo) -> Result<Self, FormatError> {
        let range = usize::try_from(info.stream_offset)
            .ok()
            .filter(|begin| *begin <= decoded_stream.len())
            .map(|begin| {
                let available_size = (decoded_stream.len() - begin) as u64;
                let size = info.uncompressed_size.min(available_size);
                begin..begin + usize::try_from(size).unwrap_or(usize::MAX)
            })
            .ok_or_else(|| {
                FormatError::corrupt(
                    FormatLocation::Table(info.ordinal),
                    CorruptionReason::TableOutsideStream,
                )
            })?;
        Ok(Self {
            bytes: decoded_stream.slice(range),
            info,
        })
    }

    /// # Returns
    ///
    /// The ERT bytes: unaligned columns back to back, in schema order.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// # Returns
    ///
    /// Whether the bytes hold the whole table.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.bytes.len() as u64 == self.info.uncompressed_size
    }

    /// # Returns
    ///
    /// The table these bytes belong to.
    #[must_use]
    pub const fn info(&self) -> &TableInfo {
        &self.info
    }

    /// # Returns
    ///
    /// The ERT bytes as shared bytes.
    #[must_use]
    pub const fn shared_bytes(&self) -> &SharedBytes {
        &self.bytes
    }
}

/// Decodes one section frame with a fresh zstd context.
///
/// # Returns
///
/// The decoded section on success.
///
/// # Errors
///
/// Returns an error if:
///
/// * Forwards [`StreamDecoder::new`]'s return values on failure.
/// * Forwards [`StreamDecoder::decode_section`]'s return values on failure.
pub fn decode_section_frame(
    frame: &[u8],
    location: FormatLocation,
    limits: &ReaderLimits,
) -> Result<SharedBytes, FormatError> {
    StreamDecoder::new()?.decode_section(frame, location, limits)
}

/// The validated sizes of one stream decode.
#[derive(Clone, Copy, Debug)]
struct DecodePlan {
    location: FormatLocation,
    prefix_size: usize,
    compressed_size: u64,
    is_full_stream: bool,
}

impl DecodePlan {
    /// Factory function.
    ///
    /// Validates `read`.
    ///
    /// # Returns
    ///
    /// The plan of `read` on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * [`FormatError::Corrupt`] if the planned prefix is larger than the stream.
    fn new(read: &StreamRead) -> Result<Self, FormatError> {
        let location = FormatLocation::PackedStream(read.stream.id);
        if read.decoded_prefix_size > read.stream.uncompressed_size {
            return Err(FormatError::corrupt(
                location,
                CorruptionReason::DecodedSizeMismatch {
                    expected_size: read.stream.uncompressed_size,
                    actual_size: read.decoded_prefix_size,
                },
            ));
        }
        Ok(Self {
            location,
            prefix_size: usize::try_from(read.decoded_prefix_size).unwrap_or(usize::MAX),
            compressed_size: read.stream.compressed_range.len(),
            is_full_stream: read.decoded_prefix_size == read.stream.uncompressed_size,
        })
    }
}

/// The sorted, disjoint byte ranges of a stream that a decode session keeps.
#[derive(Debug)]
struct RetainedRanges {
    ranges: Box<[Range<usize>]>,

    /// The index in `ranges` of the first range that does not end before the decoded bytes.
    next: usize,
}

impl RetainedRanges {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// The ranges of `ranges`, which lie inside a planned prefix of `prefix_size` bytes.
    ///
    /// # Panics
    ///
    /// Panics if `ranges` are not sorted and disjoint, or extend past `prefix_size`.
    fn new(ranges: &[Range<u64>], prefix_size: usize) -> Self {
        let mut previous_end = 0;
        let ranges = ranges
            .iter()
            .map(|range| {
                assert!(
                    previous_end <= range.start
                        && range.start <= range.end
                        && range.end <= prefix_size as u64,
                    "retained ranges must be sorted, disjoint and inside the planned prefix"
                );
                previous_end = range.end;
                let offset = |offset| {
                    usize::try_from(offset).expect("the range lies inside the planned prefix")
                };
                offset(range.start)..offset(range.end)
            })
            .collect();
        Self { ranges, next: 0 }
    }

    /// # Returns
    ///
    /// The number of bytes the ranges hold.
    fn size(&self) -> u64 {
        self.ranges.iter().map(|range| range.len() as u64).sum()
    }

    /// Moves past the ranges that end at or before stream offset `position`.
    ///
    /// # Returns
    ///
    /// The run of bytes starting at `position` that are all kept or all dropped.
    fn run_at(&mut self, position: usize) -> RetainedRun {
        while self
            .ranges
            .get(self.next)
            .is_some_and(|range| range.end <= position)
        {
            self.next += 1;
        }
        match self.ranges.get(self.next) {
            Some(range) if range.start <= position => RetainedRun {
                end: range.end,
                is_kept: true,
            },
            Some(range) => RetainedRun {
                end: range.start,
                is_kept: false,
            },
            None => RetainedRun {
                end: usize::MAX,
                is_kept: false,
            },
        }
    }
}

/// A run of stream bytes that a decode session either keeps or drops as a whole.
#[derive(Clone, Copy, Debug)]
struct RetainedRun {
    /// The stream offset past the run.
    end: usize,

    is_kept: bool,
}

/// A pooled vector whose writable region is capped at the planned prefix size, or, for a session
/// that keeps only some byte ranges, at the end of the kept run being decoded, so zstd never
/// decodes past them even when the pooled buffer is larger.
struct PrefixBuffer<'vec> {
    vec: &'vec mut Vec<u8>,
    limit: usize,
}

impl<'vec> PrefixBuffer<'vec> {
    /// Factory function.
    ///
    /// # Returns
    ///
    /// A buffer over `vec` capped at `limit` bytes.
    ///
    /// # Panics
    ///
    /// Panics if `limit` exceeds the capacity of `vec` ([`prepare_buffer`] checks it).
    fn new(vec: &'vec mut Vec<u8>, limit: usize) -> Self {
        assert!(
            limit <= vec.capacity(),
            "the prefix limit must fit the buffer capacity"
        );
        Self { vec, limit }
    }
}

// SAFETY: `capacity` returns `limit`, which `new` checked is within the vector's allocation, and
// `as_mut_ptr` points at that allocation, so zstd writes only inside it. `filled_until` is only
// called with a length zstd reports as written, which is at most `limit`.
unsafe impl WriteBuf for PrefixBuffer<'_> {
    fn as_slice(&self) -> &[u8] {
        self.vec.as_slice()
    }

    fn capacity(&self) -> usize {
        self.limit
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.vec.as_mut_ptr()
    }

    unsafe fn filled_until(&mut self, n: usize) {
        // SAFETY: the caller guarantees that the first `n <= limit <= capacity` bytes are
        // initialized.
        unsafe { self.vec.set_len(n) };
    }
}

/// Clears `buffer` for a decode of `output_size` bytes, `what` the decode writes into it.
///
/// # Errors
///
/// Returns an error if:
///
/// * [`FormatError::LimitExceeded`] if `output_size` exceeds the capacity of `buffer`.
fn prepare_buffer(
    buffer: &mut PooledBuffer,
    what: &'static str,
    output_size: u64,
) -> Result<(), FormatError> {
    let vec = buffer.as_mut_vec();
    vec.clear();
    FormatError::check_limit(what, output_size, vec.capacity() as u64)
}

/// # Returns
///
/// The corruption reason for the zstd error `code`.
fn zstd_reason(code: zstd_safe::ErrorCode) -> CorruptionReason {
    CorruptionReason::Zstd(zstd_safe::get_error_name(code).into())
}

#[cfg(test)]
mod tests {
    use clp_s_resources::BufferPool;
    use clp_s_resources::BufferPoolConfig;
    use clp_s_resources::ErrorKind;
    use clp_s_resources::MemoryBudget;
    use clp_s_resources::PooledBuffer;
    use clp_s_resources::ResourceError;

    use super::StreamDecoder;
    use super::TableBytes;
    use crate::ByteRange;
    use crate::CorruptionReason;
    use crate::FormatError;
    use crate::FormatLocation;
    use crate::PackedStreamInfo;
    use crate::ReaderLimits;
    use crate::SchemaId;
    use crate::SectionId;
    use crate::SharedBytes;
    use crate::StreamId;
    use crate::StreamRead;
    use crate::TableInfo;
    use crate::TableOrdinal;

    const STREAM_SIZE: usize = 300_000;

    /// # Returns
    ///
    /// A compressible test stream of [`STREAM_SIZE`] bytes.
    fn content() -> Vec<u8> {
        (0..STREAM_SIZE)
            .map(|index| u8::try_from((index * 7 + index / 1000) % 251).expect("below 251"))
            .collect()
    }

    /// # Returns
    ///
    /// `bytes` as one zstd frame.
    fn compress(bytes: &[u8]) -> Vec<u8> {
        zstd::encode_all(bytes, 3).expect("zstd compresses")
    }

    /// # Returns
    ///
    /// A pooled buffer with room for `capacity` bytes.
    fn buffer(capacity: u64) -> PooledBuffer {
        BufferPool::new(BufferPoolConfig::default())
            .acquire(
                capacity,
                MemoryBudget::new(None)
                    .try_reserve(capacity)
                    .expect("the budget is unlimited"),
            )
            .expect("the buffer can be allocated")
    }

    /// # Returns
    ///
    /// A plan to decode `decoded_prefix_size` bytes of a stream of `uncompressed_size` bytes
    /// stored as `frame`.
    fn stream_read(frame: &[u8], uncompressed_size: u64, decoded_prefix_size: u64) -> StreamRead {
        StreamRead {
            stream: PackedStreamInfo {
                id: StreamId::new(4),
                compressed_range: ByteRange {
                    begin: 100,
                    end: 100 + frame.len() as u64,
                },
                uncompressed_size,
            },
            decoded_prefix_size,
            tables: vec![],
        }
    }

    /// # Returns
    ///
    /// The corruption reason of `error`, which must be located in the test stream.
    fn corruption_reason(error: FormatError) -> CorruptionReason {
        match error {
            FormatError::Corrupt { location, reason } => {
                assert_eq!(location, FormatLocation::PackedStream(StreamId::new(4)));
                *reason
            }
            other => panic!("expected a corruption error, got {other:?}"),
        }
    }

    /// Decodes `read` by pushing `frame` in chunks of `chunk_size` bytes.
    ///
    /// # Returns
    ///
    /// The decoded prefix on success.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// * Forwards [`StreamDecoder::begin`]'s return values on failure.
    /// * Forwards [`super::StreamDecodeSession::push_chunk`]'s return values on failure.
    /// * Forwards [`super::StreamDecodeSession::finish`]'s return values on failure.
    fn decode_in_chunks(
        decoder: &mut StreamDecoder,
        frame: &[u8],
        read: &StreamRead,
        chunk_size: usize,
    ) -> Result<SharedBytes, FormatError> {
        let mut session = decoder.begin(read, buffer(read.decoded_prefix_size))?;
        for chunk in frame.chunks(chunk_size) {
            if session.push_chunk(decoder, chunk)? {
                break;
            }
        }
        session.finish()
    }

    #[test]
    fn decodes_whole_streams_and_prefixes() -> anyhow::Result<()> {
        let content = content();
        let frame = compress(&content);
        let mut decoder = StreamDecoder::new()?;
        for prefix_size in [STREAM_SIZE, 1, 1000, 131_072, 200_001] {
            let read = stream_read(&frame, STREAM_SIZE as u64, prefix_size as u64);
            let resident = decoder.decode_resident(&frame, &read, buffer(STREAM_SIZE as u64))?;
            assert_eq!(
                &resident[..],
                &content[..prefix_size],
                "prefix {prefix_size}"
            );
            for chunk_size in [1, 4096, frame.len()] {
                let chunked = decode_in_chunks(&mut decoder, &frame, &read, chunk_size)?;
                assert_eq!(
                    chunked, resident,
                    "prefix {prefix_size}, {chunk_size}-byte chunks"
                );
            }
        }
        let empty = decoder.decode_resident(&frame, &stream_read(&frame, 10, 0), buffer(0))?;
        assert_eq!(&empty[..], b"");
        Ok(())
    }

    #[test]
    fn frames_must_fill_their_range_exactly() -> anyhow::Result<()> {
        let content = content();
        let mut frame = compress(&content);
        frame.extend_from_slice(&[0; 4]);
        let read = stream_read(&frame, STREAM_SIZE as u64, STREAM_SIZE as u64);
        let mut decoder = StreamDecoder::new()?;
        let error = decoder
            .decode_resident(&frame, &read, buffer(STREAM_SIZE as u64))
            .expect_err("trailing bytes follow the frame");
        assert_eq!(
            corruption_reason(error),
            CorruptionReason::FrameSizeMismatch
        );

        let error = decode_in_chunks(&mut decoder, &frame, &read, 4096)
            .expect_err("trailing bytes follow the frame");
        assert_eq!(
            corruption_reason(error),
            CorruptionReason::FrameSizeMismatch
        );

        let truncated = &frame[..frame.len() - 100];
        let read = stream_read(truncated, STREAM_SIZE as u64, STREAM_SIZE as u64);
        assert!(
            decoder
                .decode_resident(truncated, &read, buffer(STREAM_SIZE as u64))
                .is_err()
        );
        assert!(decode_in_chunks(&mut decoder, truncated, &read, 4096).is_err());
        Ok(())
    }

    #[test]
    fn streams_must_decode_to_their_recorded_size() -> anyhow::Result<()> {
        let content = content();
        let frame = compress(&content);
        let mut decoder = StreamDecoder::new()?;
        for recorded_size in [STREAM_SIZE - 1, STREAM_SIZE + 1] {
            let read = stream_read(&frame, recorded_size as u64, recorded_size as u64);
            assert!(
                decoder
                    .decode_resident(&frame, &read, buffer(recorded_size as u64))
                    .is_err(),
                "a recorded size of {recorded_size} must be rejected"
            );
            assert!(
                decode_in_chunks(&mut decoder, &frame, &read, 4096).is_err(),
                "a recorded size of {recorded_size} must be rejected in chunks"
            );
        }
        let read = stream_read(&frame, STREAM_SIZE as u64 + 10, STREAM_SIZE as u64 + 5);
        let error = decoder
            .decode_resident(&frame, &read, buffer(STREAM_SIZE as u64 + 5))
            .expect_err("the stream ends before the prefix");
        assert_eq!(
            corruption_reason(error),
            CorruptionReason::DecodedSizeMismatch {
                expected_size: STREAM_SIZE as u64 + 5,
                actual_size: STREAM_SIZE as u64,
            }
        );
        Ok(())
    }

    #[test]
    fn invalid_plans_and_small_buffers_are_rejected() -> anyhow::Result<()> {
        let frame = compress(&content());
        let mut decoder = StreamDecoder::new()?;
        let read = stream_read(&frame, 10, 11);
        let error = decoder
            .decode_resident(&frame, &read, buffer(11))
            .expect_err("the prefix exceeds the stream");
        assert!(matches!(error, FormatError::Corrupt { .. }), "{error:?}");

        let read = stream_read(&frame, STREAM_SIZE as u64, STREAM_SIZE as u64);
        let small = BufferPool::new(BufferPoolConfig::default())
            .acquire(16, MemoryBudget::new(None).try_reserve(16)?)?;
        let capacity = {
            let mut probe = small;
            let capacity = probe.as_mut_vec().capacity();
            assert!(capacity < STREAM_SIZE, "the pool returned {capacity} bytes");
            decoder
                .begin(&read, probe)
                .expect_err("the buffer is too small");
            capacity
        };
        let error = decoder
            .decode_resident(&frame, &read, buffer(16))
            .expect_err("the buffer is too small");
        assert!(
            matches!(error, FormatError::LimitExceeded { limit_size, .. } if limit_size >= 16),
            "{error:?} (capacity {capacity})"
        );
        Ok(())
    }

    #[test]
    fn chunks_after_the_frame_ends_are_corrupt() -> anyhow::Result<()> {
        let content = content();
        let frame = compress(&content);
        let read = stream_read(&frame, STREAM_SIZE as u64, STREAM_SIZE as u64);
        let mut decoder = StreamDecoder::new()?;
        let mut session = decoder.begin(&read, buffer(STREAM_SIZE as u64))?;
        assert!(session.push_chunk(&mut decoder, &frame)?);
        assert!(
            session.push_chunk(&mut decoder, b"more")?,
            "a finished session ignores further chunks"
        );
        assert_eq!(&session.finish()?[..], content.as_slice());

        let mut session = decoder.begin(&read, buffer(STREAM_SIZE as u64))?;
        assert!(!session.push_chunk(&mut decoder, &frame[..100])?);
        let error = session.finish().expect_err("the frame is incomplete");
        assert!(
            matches!(
                corruption_reason(error),
                CorruptionReason::DecodedSizeMismatch { .. }
            ),
            "finishing early is an error"
        );
        Ok(())
    }

    #[test]
    fn sessions_stop_at_targets_and_continue_in_place() -> anyhow::Result<()> {
        let content = content();
        let frame = compress(&content);
        let mut decoder = StreamDecoder::new()?;
        for prefix_size in [STREAM_SIZE, 200_001] {
            let read = stream_read(&frame, STREAM_SIZE as u64, prefix_size as u64);
            for chunk_size in [4096, frame.len()] {
                let mut session = decoder.begin(&read, buffer(prefix_size as u64))?;
                let allocation = session.decoded().as_ptr();
                let mut chunks = frame.chunks(chunk_size);
                let mut pending: &[u8] = &[];
                for target in [1, 70_000, 70_001, 150_000, prefix_size] {
                    while !session.has_decoded(target as u64) {
                        if pending.is_empty() {
                            pending = chunks.next().expect("the frame holds the target");
                        }
                        let consumed =
                            session.decode_until(&mut decoder, pending, target as u64)?;
                        pending = &pending[consumed..];
                    }
                    let shared = session.share();
                    assert!(shared.len() >= target, "target {target}: {}", shared.len());
                    assert_eq!(&shared[..], &content[..shared.len()], "target {target}");
                    assert_eq!(shared.as_ptr(), allocation);
                    assert!(!session.try_reclaim(), "the shared bytes are alive");
                    drop(shared);
                    assert!(session.try_reclaim());
                }
                assert_eq!(session.decoded(), &content[..prefix_size]);
                assert_eq!(&session.finish()?[..], &content[..prefix_size]);
            }
        }
        Ok(())
    }

    #[test]
    fn unstable_sessions_stop_exactly_at_intermediate_targets() -> anyhow::Result<()> {
        let content = content();
        let frame = compress(&content);
        let read = stream_read(&frame, STREAM_SIZE as u64, 200_000);
        let mut decoder = StreamDecoder::new()?;
        let mut session = decoder.begin(&read, buffer(200_000))?;
        let consumed = session.decode_until(&mut decoder, &frame, 12_345)?;
        assert!(consumed <= frame.len());
        assert_eq!(session.decoded(), &content[..12_345]);
        session.decode_until(&mut decoder, &frame[consumed..], 200_000)?;
        assert!(session.has_decoded(200_000));
        assert_eq!(&session.finish()?[..], &content[..200_000]);
        Ok(())
    }

    #[test]
    fn retaining_sessions_keep_their_ranges_across_ring_boundaries() -> anyhow::Result<()> {
        const RING_SIZE: u64 = StreamDecoder::RING_SIZE as u64;
        const STREAM_SIZE: u64 = 4 * RING_SIZE + 1000;
        let content: Vec<u8> = (0..STREAM_SIZE)
            .map(|index| u8::try_from((index * 7 + index / 1000) % 251).expect("below 251"))
            .collect();
        let frame = compress(&content);
        let retained = [
            0..100,
            RING_SIZE - 10..RING_SIZE + 10,
            RING_SIZE + 10..RING_SIZE + 20,
            2 * RING_SIZE + 5..3 * RING_SIZE + 7,
        ];
        let kept_before = |end: u64| -> Vec<u8> {
            retained
                .iter()
                .filter(|range| range.start < end)
                .flat_map(|range| {
                    let range = usize::try_from(range.start).expect("inside the stream")
                        ..usize::try_from(range.end.min(end)).expect("inside the stream");
                    content[range].iter().copied()
                })
                .collect()
        };
        let mut decoder = StreamDecoder::new()?;
        for prefix_size in [STREAM_SIZE, 3 * RING_SIZE + 500] {
            let read = stream_read(&frame, STREAM_SIZE, prefix_size);
            for chunk_size in [4096, frame.len()] {
                let kept = kept_before(prefix_size);
                let mut session =
                    decoder.begin_retaining(&read, &retained, buffer(kept.len() as u64))?;
                let mut chunks = frame.chunks(chunk_size);
                let mut pending: &[u8] = &[];
                let mut held = Vec::new();
                for target in [
                    50,
                    RING_SIZE - 20,
                    RING_SIZE,
                    2 * RING_SIZE + 5,
                    3 * RING_SIZE + 7,
                    prefix_size,
                ] {
                    while !session.has_decoded(target) {
                        if pending.is_empty() {
                            pending = chunks.next().expect("the frame holds the target");
                        }
                        let consumed = session.decode_until(&mut decoder, pending, target)?;
                        pending = &pending[consumed..];
                    }
                    assert_eq!(session.decoded_size(), target, "{chunk_size}-byte chunks");
                    assert_eq!(
                        session.decoded(),
                        kept_before(target).as_slice(),
                        "target {target}, {chunk_size}-byte chunks"
                    );
                    held.push((target, session.share()));
                    assert!(!session.try_reclaim(), "the shared bytes are alive");
                    session.continue_in(buffer(kept.len() as u64))?;
                }
                assert_eq!(&session.finish()?[..], kept.as_slice());
                for (target, shared) in held {
                    assert_eq!(
                        &shared[..],
                        kept_before(target).as_slice(),
                        "target {target}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    #[should_panic(expected = "not decoding this session")]
    fn sessions_reject_a_decoder_that_moved_on() {
        let frame = compress(&content());
        let read = stream_read(&frame, STREAM_SIZE as u64, STREAM_SIZE as u64);
        let mut decoder = StreamDecoder::new().expect("zstd allocates a context");
        let mut session = decoder
            .begin(&read, buffer(STREAM_SIZE as u64))
            .expect("the plan fits the buffer");
        let _next = decoder
            .begin(&read, buffer(STREAM_SIZE as u64))
            .expect("the plan fits the buffer");
        let _ = session.decode_until(&mut decoder, &frame, 1);
    }

    #[test]
    fn sections_decode_under_the_limit() -> anyhow::Result<()> {
        let content = content();
        let frame = compress(&content);
        let mut decoder = StreamDecoder::new()?;
        let location = FormatLocation::Section(SectionId::SchemaTree);
        let section = decoder.decode_section(&frame, location, &ReaderLimits::default())?;
        assert_eq!(&section[..], content.as_slice());

        let limits = ReaderLimits {
            max_section_decoded_size: 1000,
            ..ReaderLimits::default()
        };
        let error = decoder
            .decode_section(&frame, location, &limits)
            .expect_err("the bound exceeds 1000 bytes");
        assert!(
            matches!(error, FormatError::LimitExceeded { .. }),
            "{error:?}"
        );

        for invalid in [
            &frame[..frame.len() - 1],
            &[0x28, 0xb5, 0x2f][..],
            b"not zstd",
        ] {
            let error = decoder
                .decode_section(invalid, location, &ReaderLimits::default())
                .expect_err("the frame is invalid");
            assert!(
                matches!(
                    error,
                    FormatError::Corrupt {
                        location: error_location,
                        ..
                    } if error_location == location
                ),
                "{error:?}"
            );
        }
        let mut trailing = frame;
        trailing.push(0);
        let error = decoder
            .decode_section(&trailing, location, &ReaderLimits::default())
            .expect_err("a byte follows the frame");
        assert!(
            matches!(
                &error,
                FormatError::Corrupt { reason, .. }
                    if **reason == CorruptionReason::FrameSizeMismatch
            ),
            "{error:?}"
        );
        Ok(())
    }

    #[test]
    fn unallocatable_section_buffers_are_resource_errors() -> anyhow::Result<()> {
        const CONTENT_SIZE: u64 = 1 << 62;
        // A single-segment frame declaring an 8-byte content size, followed by one empty, last,
        // raw block.
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
        frame.extend_from_slice(&CONTENT_SIZE.to_le_bytes());
        frame.extend_from_slice(&[0x01, 0x00, 0x00]);
        let limits = ReaderLimits {
            max_section_decoded_size: u64::MAX,
            ..ReaderLimits::default()
        };
        let error = StreamDecoder::new()?
            .decode_section(
                &frame,
                FormatLocation::Section(SectionId::SchemaTree),
                &limits,
            )
            .expect_err("a 4 EiB buffer cannot be allocated");
        assert!(
            matches!(
                error,
                FormatError::Resource(ResourceError::AllocationFailed { size: CONTENT_SIZE })
            ),
            "{error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::ResourceExhausted);
        Ok(())
    }

    #[test]
    fn table_bytes_must_lie_inside_the_stream() -> anyhow::Result<()> {
        let stream = SharedBytes::from_static(b"0123456789");
        let info = TableInfo {
            ordinal: TableOrdinal::new(2),
            schema_id: SchemaId::new(0),
            stream_id: StreamId::new(0),
            stream_offset: 3,
            uncompressed_size: 4,
            num_rows: 1,
            first_record_ordinal: 0,
        };
        let table = TableBytes::new(&stream, info)?;
        assert_eq!(table.as_bytes(), b"3456");
        assert_eq!(table.info(), &info);
        assert_eq!(table.shared_bytes().as_ptr(), stream[3..].as_ptr());

        for (stream_offset, uncompressed_size) in [(3, 8), (11, 0), (u64::MAX, 2)] {
            let error = TableBytes::new(
                &stream,
                TableInfo {
                    stream_offset,
                    uncompressed_size,
                    ..info
                },
            )
            .expect_err("the table is outside the stream");
            assert!(
                matches!(
                    &error,
                    FormatError::Corrupt { location: FormatLocation::Table(ordinal), reason }
                        if *ordinal == TableOrdinal::new(2)
                            && **reason == CorruptionReason::TableOutsideStream
                ),
                "{error:?}"
            );
        }
        Ok(())
    }
}
