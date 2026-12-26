#ifndef CLP_S_PACKEDSTREAMREADER_HPP
#define CLP_S_PACKEDSTREAMREADER_HPP

#include <cstddef>
#include <memory>
#include <string>
#include <vector>

#include <ystdlib/error_handling/Result.hpp>

#include "../clp/ReaderInterface.hpp"
#include "ArchiveReaderAdaptor.hpp"
#include "TraceableException.hpp"
#include "ZstdDecompressor.hpp"

namespace clp_s {
/**
 * PackedStreamReader ensures that the tables section of an archive is read safely. Any attempt to
 * read the tables section without loading the tables metadata, and any attempt to read tables
 * section out of order will throw. As well, any incorrect usage of this class (e.g. closing without
 * opening) will throw.
 */
class PackedStreamReader {
public:
    class OperationFailed : public TraceableException {
    public:
        // Constructors
        OperationFailed(ErrorCode error_code, char const* const filename, int line_number)
                : TraceableException(error_code, filename, line_number) {}
    };

    struct PackedStreamMetadata {
        PackedStreamMetadata(size_t offset, size_t size)
                : file_offset(offset),
                  uncompressed_size(size) {}

        size_t file_offset;
        size_t uncompressed_size;
    };

    /**
     * Reads packed stream metadata from the provided compression stream. Must be invoked before
     * reading packed streams.
     * @param decompressor an open ZstdDecompressor pointing to the packed stream metadata
     * @return A void result on success, or an error code indicating the failure:
     * - Forwards `ReaderUtils::try_uint64_to_size_t`'s return values on failure.
     */
    [[nodiscard]] auto read_metadata(ZstdDecompressor& decompressor)
            -> ystdlib::error_handling::Result<void>;

    /**
     * Opens a file reader for the tables section. Must be invoked before reading packed streams.
     * @param adaptor a reader adaptor for the archive
     */
    void open_packed_streams(std::shared_ptr<ArchiveReaderAdaptor> adaptor);

    /**
     * Closes the file reader for the tables section.
     */
    void close();

    /**
     * Decompresses a stream with a given stream_id and returns it. This function must be called
     * strictly in ascending stream_id order. If this function is called twice for the same stream
     * or if a stream with lower id is requested after a stream with higher id then an error is
     * thrown.
     *
     * Note: the buffer and buffer size are returned by reference. This is to support the use case
     * where the caller wants to re-use the same buffer for multiple streams to avoid allocations
     * when they already have a sufficiently large buffer. If no buffer is provided or the provided
     * buffer is too small calling read_stream will create a buffer exactly as large as the stream
     * being decompressed.
     *
     * @param stream_id
     * @param buf a shared ptr to the buffer where the stream will be read. The buffer gets resized
     * if it is too small to contain the requested stream.
     * @param buf_size the size of the underlying buffer owned by buf -- passed and updated by
     * reference
     */
    void read_stream(size_t stream_id, std::shared_ptr<char[]>& buf, size_t& buf_size);

    /**
     * Decompresses a stream into the caller's buffer. The rules of `read_stream` for the order of
     * streams also apply to this method.
     * @param stream_id
     * @param buf A buffer with room for the stream's uncompressed size.
     */
    auto read_stream_into(size_t stream_id, char* buf) -> void;

    [[nodiscard]] size_t get_uncompressed_stream_size(size_t stream_id) const {
        return m_stream_metadata.at(stream_id).uncompressed_size;
    }

    [[nodiscard]] auto get_num_streams() const -> size_t { return m_stream_metadata.size(); }

    /**
     * @return The number of bytes read from the tables section so far.
     */
    [[nodiscard]] auto get_num_compressed_bytes_read() const -> size_t {
        return m_num_compressed_bytes_read;
    }

    /**
     * @return The number of bytes of the tables section decompressed so far.
     */
    [[nodiscard]] auto get_num_decompressed_bytes() const -> size_t {
        return m_num_decompressed_bytes;
    }

private:
    enum PackedStreamReaderState {
        Uninitialized,
        MetadataRead,
        PackedStreamsOpened,
        ReadingPackedStreams
    };

    /**
     * Checks that a stream can be read next, and marks it as read.
     * @param stream_id
     */
    auto advance_to_stream(size_t stream_id) -> void;

    auto decompress_stream(size_t stream_id, char* buf) -> void;

    std::vector<PackedStreamMetadata> m_stream_metadata;
    std::shared_ptr<ArchiveReaderAdaptor> m_adaptor;
    std::unique_ptr<clp::ReaderInterface> m_packed_stream_reader;
    ZstdDecompressor m_packed_stream_decompressor;
    PackedStreamReaderState m_state{PackedStreamReaderState::Uninitialized};
    size_t m_begin_offset{};
    size_t m_prev_stream_id{0ULL};
    size_t m_num_compressed_bytes_read{0};
    size_t m_num_decompressed_bytes{0};
};
}  // namespace clp_s

#endif  // CLP_S_PACKEDSTREAMREADER_HPP
