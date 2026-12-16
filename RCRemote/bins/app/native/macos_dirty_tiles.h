#ifndef RCR_MACOS_DIRTY_TILES_H
#define RCR_MACOS_DIRTY_TILES_H

#if defined(RCR_MACOS_CHROMA_EXPERIMENT) && defined(__aarch64__)
#import <CoreVideo/CoreVideo.h>

enum {
    RCRDirtyWidth = 32,
    RCRDirtyHeight = 16,
    RCRMaxDirtyTiles = (1920 / RCRDirtyWidth) * (1920 / RCRDirtyHeight),
};

#define RCRDirtyStampKey CFSTR("com.computerization.rcremote.DirtyTileStamps")

static inline size_t rcr_dirty_tile_count(size_t width, size_t height) {
    return ((width + RCRDirtyWidth - 1) / RCRDirtyWidth) *
        ((height + RCRDirtyHeight - 1) / RCRDirtyHeight);
}

CVPixelBufferRef rcr_macos_chroma_convert_capture(void *context, CVPixelBufferRef bgra,
                                                 CVPixelBufferPoolRef pool, uint64_t sequence);
#endif

#endif
