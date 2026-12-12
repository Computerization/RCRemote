// HEVC access units from Media Foundation may use Annex B or hvcC lengths.
class Hevc {
public:
    void read_header(IMFMediaType* type, bool replace = true) {
        UINT32 size = 0;
        if (FAILED(type->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) || !size) return;
        std::vector<BYTE> header(size);
        if (FAILED(type->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header.data(), size, nullptr))) return;
        auto store = [this, replace](const BYTE* b, const BYTE* e) { cache(b, e, replace); };
        const BYTE* p = header.data();
        const BYTE* end = p + size;
        if (visit_annex_b(p, end, store) || size < 23 || *p != 1) return;

        // hvcC stores lengthSizeMinusOne at byte 21 and numOfArrays at byte 22.
        const unsigned lengths = (p[21] & 3) + 1;
        unsigned arrays = p[22];
        p += 23;
        std::array<std::vector<BYTE>, 3> header_sets;
        while (arrays--) {
            if (end - p < 3) return;
            const unsigned type = p[0] & 0x3f;
            unsigned count = p[1] * 256u + p[2];
            p += 3;
            while (count--) {
                if (end - p < 2) return;
                const size_t bytes = p[0] * 256u + p[1];
                p += 2;
                if (bytes > size_t(end - p) || !valid_nal(p, p + bytes) || nal_type(p) != type) return;
                if (type >= 32 && type <= 34) header_sets[type - 32].assign(p, p + bytes);
                p += bytes;
            }
        }
        if (p != end) return;
        length_bytes_ = lengths;
        for (size_t i = 0; i < sets_.size(); ++i) {
            if (!header_sets[i].empty() && (replace || sets_[i].empty())) sets_[i] = std::move(header_sets[i]);
        }
    }

    Packet normalize(const BYTE* begin, size_t size, IMFTransform* mft, DWORD stream) {
        Packet packet;
        packet.bytes.reserve(size);
        bool vcl = false;
        unsigned inline_sets = 0;
        size_t after_aud = 0;
        auto visit = [&](const BYTE* b, const BYTE* e) {
            if (!valid_nal(b, e)) check(MF_E_INVALID_STREAM_DATA);
            const unsigned type = nal_type(b);
            if (type >= 32 && type <= 34) {
                cache(b, e);
                if (!vcl) inline_sets |= 1u << (type - 32);
            }
            const bool leading_aud = packet.bytes.empty() && type == 35;
            append_nal(packet.bytes, b, e);
            if (leading_aud) after_aud = packet.bytes.size();
            vcl |= type < 32;
            // Preserve the existing ABI keyframe flag. For HEVC it indicates IRAP,
            // including CRA and BLA access units as well as IDR.
            packet.idr |= type >= 16 && type <= 23;
        };

        const auto end = begin + size;
        if (length_bytes_ && valid_lengths(begin, end, length_bytes_)) {
            visit_length_prefixed(begin, end, length_bytes_, visit);
        } else if (!visit_annex_b(begin, end, visit)) {
            if (!packet.bytes.empty() || !valid_lengths(begin, end, 4)) check(MF_E_INVALID_STREAM_DATA);
            visit_length_prefixed(begin, end, 4, visit);
        }

        if (!vcl) return {};
        if (packet.idr && inline_sets != 7) {
            if (!all_sets()) {
                ComPtr<IMFMediaType> current;
                if (SUCCEEDED(mft->GetOutputCurrentType(stream, &current))) read_header(current.Get(), false);
            }
            if (!all_sets()) check(MF_E_INVALID_STREAM_DATA);
            std::vector<BYTE> prefix;
            for (const auto& set : sets_) append_nal(prefix, set.data(), set.data() + set.size());
            packet.bytes.insert(packet.bytes.begin() + after_aud, prefix.begin(), prefix.end());
        }
        return packet;
    }

private:
    static unsigned nal_type(const BYTE* b) { return (b[0] >> 1) & 0x3f; }

    static bool valid_nal(const BYTE* b, const BYTE* e) {
        return e - b >= 2 && !(b[0] & 0x80) && (b[1] & 7);
    }

    template<class Visit>
    static bool visit_length_prefixed(const BYTE* p, const BYTE* end, unsigned width, Visit visit) {
        while (p != end) {
            if (size_t(end - p) < width) return false;
            size_t len = 0;
            for (unsigned i = 0; i < width; ++i) len = (len << 8) | *p++;
            if (len > size_t(end - p) || !valid_nal(p, p + len)) return false;
            visit(p, p + len);
            p += len;
        }
        return true;
    }

    static bool valid_lengths(const BYTE* begin, const BYTE* end, unsigned width) {
        return visit_length_prefixed(begin, end, width, [](const BYTE*, const BYTE*) {});
    }

    void cache(const BYTE* b, const BYTE* e, bool replace = true) {
        if (!valid_nal(b, e)) return;
        const unsigned type = nal_type(b);
        if (type >= 32 && type <= 34) {
            auto& set = sets_[type - 32];
            if (replace || set.empty()) set.assign(b, e);
        }
    }

    bool all_sets() const {
        return std::all_of(sets_.begin(), sets_.end(), [](const auto& set) { return !set.empty(); });
    }

    std::array<std::vector<BYTE>, 3> sets_;
    unsigned length_bytes_ = 0;
};
