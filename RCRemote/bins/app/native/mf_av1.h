// Inspect one AV1 low-overhead temporal unit. The wire format carries
// sized OBUs directly, without IVF or AV1 Annex B framing.
struct Av1Obus {
    const BYTE* sequence = nullptr;
    size_t sequenceBytes = 0;
    size_t delimiterBytes = 0;
    bool reduced = false;
    bool frame = false;
    bool key = false;
};

inline bool inspectAv1(const BYTE* data, size_t size, bool reduced, Av1Obus& result) {
    for (size_t offset = 0; offset < size;) {
        const size_t start = offset;
        const BYTE header = data[offset++];
        if ((header & 0x81) || !(header & 0x02)) return false;
        if (header & 0x04) {
            if (offset == size || (data[offset++] & 0x07)) return false;
        }
        uint64_t length = 0;
        for (unsigned shift = 0;; shift += 7) {
            if (offset == size || shift == 56) return false;
            const BYTE byte = data[offset++];
            length |= uint64_t(byte & 0x7f) << shift;
            if (!(byte & 0x80)) break;
        }
        if (length > size - offset) return false;
        const unsigned type = (header >> 3) & 15;
        if (type == 2 && start == 0) result.delimiterBytes = offset + size_t(length);
        if (type == 1) {
            if (!length) return false;
            result.sequence = data + start;
            result.sequenceBytes = offset + size_t(length) - start;
            result.reduced = reduced = (data[offset] & 0x08) != 0;
        }
        if ((type == 3 || type == 6) && !result.frame) {
            if (!length) return false;
            result.frame = true;
            // show_existing_frame=0, frame_type=KEY_FRAME, show_frame=1.
            result.key = reduced || (data[offset] & 0xf0) == 0x10;
        }
        offset += size_t(length);
    }
    return true;
}
