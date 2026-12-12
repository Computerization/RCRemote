#define GL_SILENCE_DEPRECATION
#import <CoreVideo/CoreVideo.h>
#import <CoreVideo/CVPixelBufferIOSurface.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <OpenGL/CGLIOSurface.h>
#import <OpenGL/OpenGL.h>
#import <OpenGL/gl3.h>
#import <dispatch/dispatch.h>
#include <stdbool.h>
#include <stdint.h>
#include "macos_video_present_color.h"

enum { RcrBgra = 1, RcrNv12 = 2 };

static CVPixelBufferRef new_surface(OSType format, size_t width, size_t height) {
    NSDictionary *attributes = @{
        (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey: @YES,
    };
    CVPixelBufferRef pixels = NULL;
    if (CVPixelBufferCreate(kCFAllocatorDefault, width, height, format,
            (__bridge CFDictionaryRef)attributes, &pixels) != kCVReturnSuccess)
        return NULL;
    return pixels;
}

static bool can_blit(void) {
    if (!CGLGetCurrentContext()) return false;
    GLint major = 0, sample_buffers = 0;
    glGetIntegerv(GL_MAJOR_VERSION, &major);
    glGetIntegerv(GL_SAMPLE_BUFFERS, &sample_buffers);
    return major >= 3 && sample_buffers == 0;
}

// Glow has already set the scissor for this callback. Preserve it for real
// draws and composite to Glow's current draw target, including child viewports.
static bool blit(CVPixelBufferRef pixels, GLint x, GLint y, GLsizei w, GLsizei h,
                 bool probe) {
    CGLContextObj context = CGLGetCurrentContext();
    IOSurfaceRef surface = CVPixelBufferGetIOSurface(pixels);
    if (!context || !surface || CVPixelBufferIsPlanar(pixels) ||
        CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA)
        return false;

    GLsizei width = (GLsizei)CVPixelBufferGetWidth(pixels);
    GLsizei height = (GLsizei)CVPixelBufferGetHeight(pixels);
    GLint read, draw, texture, renderbuffer;
    glGetIntegerv(GL_READ_FRAMEBUFFER_BINDING, &read);
    glGetIntegerv(GL_DRAW_FRAMEBUFFER_BINDING, &draw);
    glGetIntegerv(GL_TEXTURE_BINDING_RECTANGLE, &texture);
    glGetIntegerv(GL_RENDERBUFFER_BINDING, &renderbuffer);

    GLuint source = 0, fbo = 0, probe_fbo = 0, probe_target = 0;
    bool ok = false;
    GLboolean scissor = glIsEnabled(GL_SCISSOR_TEST);
    glGenTextures(1, &source);
    glGenFramebuffers(1, &fbo);
    if (!source || !fbo) goto done;
    glBindTexture(GL_TEXTURE_RECTANGLE, source);
    if (CGLTexImageIOSurface2D(context, GL_TEXTURE_RECTANGLE, GL_RGBA8, width, height,
            GL_BGRA, GL_UNSIGNED_INT_8_8_8_8_REV, surface, 0) != kCGLNoError)
        goto done;
    glBindFramebuffer(GL_READ_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                           GL_TEXTURE_RECTANGLE, source, 0);
    glReadBuffer(GL_COLOR_ATTACHMENT0);
    if (glCheckFramebufferStatus(GL_READ_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE)
        goto done;
    if (probe) {
        // Exercise a real blit without painting over the app during discovery.
        glGenRenderbuffers(1, &probe_target);
        glGenFramebuffers(1, &probe_fbo);
        if (!probe_target || !probe_fbo) goto done;
        glBindRenderbuffer(GL_RENDERBUFFER, probe_target);
        glRenderbufferStorage(GL_RENDERBUFFER, GL_RGBA8, w, h);
        glBindFramebuffer(GL_DRAW_FRAMEBUFFER, probe_fbo);
        glFramebufferRenderbuffer(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                                  GL_RENDERBUFFER, probe_target);
        if (glCheckFramebufferStatus(GL_DRAW_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE)
            goto done;
        glDisable(GL_SCISSOR_TEST);
    }
    // CoreVideo row zero is the top of the picture. GL's origin is bottom left.
    glBlitFramebuffer(0, height, width, 0, x, y, x + w, y + h,
                      GL_COLOR_BUFFER_BIT, GL_LINEAR);
    // A GL texture name alone cannot keep VT from recycling the pixel buffer
    // or a later frame from reusing the Metal output surface. Finish sampling
    // while the callback still holds both leases.
    glFinish();
    ok = glGetError() == GL_NO_ERROR;

done:
    if (probe && scissor) glEnable(GL_SCISSOR_TEST);
    glBindFramebuffer(GL_READ_FRAMEBUFFER, (GLuint)read);
    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, (GLuint)draw);
    glBindTexture(GL_TEXTURE_RECTANGLE, (GLuint)texture);
    glBindRenderbuffer(GL_RENDERBUFFER, (GLuint)renderbuffer);
    glDeleteFramebuffers(1, &fbo);
    glDeleteFramebuffers(1, &probe_fbo);
    glDeleteRenderbuffers(1, &probe_target);
    glDeleteTextures(1, &source);
    return ok;
}

static NSString *const RcrNv12Kernel =
    @"#include <metal_stdlib>\n"
     "using namespace metal;\n"
     "kernel void nv12_to_bgra(texture2d<float, access::read> y [[texture(0)]],\n"
     "                         texture2d<float, access::sample> uv [[texture(1)]],\n"
     "                         texture2d<float, access::write> dst [[texture(2)]],\n"
     "                         constant float4 *coeff [[buffer(0)]],\n"
     "                         uint2 p [[thread_position_in_grid]]) {\n"
     "  uint2 size = uint2(dst.get_width(), dst.get_height());\n"
     "  if (any(p >= size)) return;\n"
     "  constexpr sampler s(coord::normalized, address::clamp_to_edge, filter::linear);\n"
     "  float2 cbcr = uv.sample(s, (float2(p) + coeff[3].xy) / float2(size), level(0.0)).rg;\n"
     "  float4 yuv = float4(y.read(p).r, cbcr, 1.0);\n"
     "  dst.write(float4(saturate(float3(dot(coeff[0], yuv), dot(coeff[1], yuv),\n"
     "                                  dot(coeff[2], yuv))), 1.0), p);\n"
     "}\n";

static bool describe_nv12(CVPixelBufferRef pixels, RcrColor *color) {
    const OSType format = CVPixelBufferGetPixelFormatType(pixels);
    if ((format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
         format != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) ||
        CVPixelBufferGetPlaneCount(pixels) != 2)
        return false;
    const size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    if (!width || width > 4096 || !height || height > 4096 || (width & 1) || (height & 1) ||
        CVPixelBufferGetWidthOfPlane(pixels, 0) != width ||
        CVPixelBufferGetHeightOfPlane(pixels, 0) != height ||
        CVPixelBufferGetWidthOfPlane(pixels, 1) != width / 2 ||
        CVPixelBufferGetHeightOfPlane(pixels, 1) != height / 2)
        return false;

    CFTypeRef transfer = CVBufferCopyAttachment(pixels, kCVImageBufferTransferFunctionKey, NULL);
    bool hdr = transfer &&
        (CFEqual(transfer, kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ) ||
         CFEqual(transfer, kCVImageBufferTransferFunction_ITU_R_2100_HLG));
    if (transfer) CFRelease(transfer);
    if (hdr) return false;

    // Default to the customary SD or HD matrix when the bitstream omits it.
    float kr = 0.2126f, kb = 0.0722f;
    CFTypeRef matrix = CVBufferCopyAttachment(pixels, kCVImageBufferYCbCrMatrixKey, NULL);
    if (matrix && CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_2020)) {
        kr = 0.2627f; kb = 0.0593f;
    } else if ((matrix && CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4)) ||
               (!matrix && width < 1280 && height < 720)) {
        kr = 0.2990f; kb = 0.1140f;
    } else if (matrix && !CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2)) {
        CFRelease(matrix);
        return false;
    }
    if (matrix) CFRelease(matrix);

    CFTypeRef location = CVBufferCopyAttachment(pixels, kCVImageBufferChromaLocationTopFieldKey, NULL);
    CFTypeRef bottom = CVBufferCopyAttachment(pixels, kCVImageBufferChromaLocationBottomFieldKey, NULL);
    float chroma_x = 0.5f, chroma_y = 0.5f;
    bool supported = !bottom || (location && CFEqual(location, bottom));
    if (bottom) CFRelease(bottom);
    if (location) {
        if (CFEqual(location, kCVImageBufferChromaLocation_Left)) {
            chroma_x = 1.0f;
        } else if (CFEqual(location, kCVImageBufferChromaLocation_TopLeft)) {
            chroma_x = 1.0f; chroma_y = 1.0f;
        } else if (!CFEqual(location, kCVImageBufferChromaLocation_Center)) {
            supported = false;
        }
        CFRelease(location);
    }
    if (!supported) return false;

    *color = rcr_nv12_color(kr, kb, format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                            chroma_x, chroma_y);
    return true;
}

bool rcr_macos_video_nv12_read_bgra(CVPixelBufferRef pixels, uint8_t *bgra) {
    RcrColor color;
    if (!describe_nv12(pixels, &color) ||
        CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return false;
    const size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);
    const size_t y_pitch = CVPixelBufferGetBytesPerRowOfPlane(pixels, 0);
    const size_t uv_pitch = CVPixelBufferGetBytesPerRowOfPlane(pixels, 1);
    const uint8_t *y_plane = CVPixelBufferGetBaseAddressOfPlane(pixels, 0);
    const uint8_t *uv_plane = CVPixelBufferGetBaseAddressOfPlane(pixels, 1);
    const bool ok = y_plane && uv_plane && y_pitch >= width && uv_pitch >= width;
    if (ok)
        rcr_nv12_to_bgra(y_plane, y_pitch, uv_plane, uv_pitch, bgra, width, height, &color);
    CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
    return ok;
}

uint8_t rcr_macos_video_present_format(CVPixelBufferRef pixels) {
    if (!CVPixelBufferGetIOSurface(pixels)) return 0;
    const OSType format = CVPixelBufferGetPixelFormatType(pixels);
    if (format == kCVPixelFormatType_32BGRA)
        return CVPixelBufferIsPlanar(pixels) ? 0 : RcrBgra;
    RcrColor color;
    return describe_nv12(pixels, &color) ? RcrNv12 : 0;
}

@interface RcrMetalVideo : NSObject
- (bool)blitNv12:(CVPixelBufferRef)pixels x:(GLint)x y:(GLint)y
          width:(GLsizei)w height:(GLsizei)h probe:(bool)probe;
@end

@implementation RcrMetalVideo {
    id<MTLCommandQueue> _queue;
    id<MTLComputePipelineState> _pipeline;
    CVMetalTextureCacheRef _cache;
    CVPixelBufferRef _scratch;
    CVMetalTextureRef _scratch_texture;
}

- (instancetype)init {
    self = [super init];
    if (!self) return nil;
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    _queue = [device newCommandQueue];
    id<MTLLibrary> library = [device newLibraryWithSource:RcrNv12Kernel options:nil error:NULL];
    id<MTLFunction> function = [library newFunctionWithName:@"nv12_to_bgra"];
    if (!_queue || !function) return nil;
    _pipeline = [device newComputePipelineStateWithFunction:function error:NULL];
    if (!_pipeline || CVMetalTextureCacheCreate(kCFAllocatorDefault, NULL, device,
            NULL, &_cache) != kCVReturnSuccess)
        return nil;
    return self;
}

- (void)dealloc {
    if (_scratch_texture) CFRelease(_scratch_texture);
    if (_scratch) CVPixelBufferRelease(_scratch);
    if (_cache) CFRelease(_cache);
}

- (bool)blitNv12:(CVPixelBufferRef)pixels x:(GLint)x y:(GLint)y
          width:(GLsizei)w height:(GLsizei)h probe:(bool)probe {
    RcrColor color;
    if (!CVPixelBufferGetIOSurface(pixels) || !describe_nv12(pixels, &color))
        return false;
    const size_t width = CVPixelBufferGetWidth(pixels), height = CVPixelBufferGetHeight(pixels);

    // Protect the reusable output surface through both the Metal write and
    // CGL read, even if separate viewport callbacks use this object.
    @synchronized (self) {
        if (!_scratch || CVPixelBufferGetWidth(_scratch) != width ||
            CVPixelBufferGetHeight(_scratch) != height) {
            if (_scratch_texture) {
                CFRelease(_scratch_texture);
                _scratch_texture = NULL;
            }
            if (_scratch) CVPixelBufferRelease(_scratch);
            _scratch = new_surface(kCVPixelFormatType_32BGRA, width, height);
            if (!_scratch) return false;
        }
        if (!_scratch_texture) {
            NSDictionary *write = @{(__bridge NSString *)kCVMetalTextureUsage: @(MTLTextureUsageShaderWrite)};
            if (CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _cache, _scratch,
                    (__bridge CFDictionaryRef)write, MTLPixelFormatBGRA8Unorm, width, height, 0,
                    &_scratch_texture) != kCVReturnSuccess)
                return false;
        }

        CVMetalTextureRef y_tex = NULL, uv_tex = NULL;
        bool imported =
            CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _cache, pixels, NULL,
                MTLPixelFormatR8Unorm, width, height, 0, &y_tex) == kCVReturnSuccess &&
            CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, _cache, pixels, NULL,
                MTLPixelFormatRG8Unorm, width / 2, height / 2, 1, &uv_tex) == kCVReturnSuccess;
        bool ok = false;
        if (imported) {
            id<MTLTexture> y_plane = CVMetalTextureGetTexture(y_tex);
            id<MTLTexture> uv_plane = CVMetalTextureGetTexture(uv_tex);
            id<MTLTexture> bgra = CVMetalTextureGetTexture(_scratch_texture);
            id<MTLCommandBuffer> command = [_queue commandBuffer];
            id<MTLComputeCommandEncoder> encoder = [command computeCommandEncoder];
            if (y_plane && uv_plane && bgra && command && encoder) {
                [encoder setComputePipelineState:_pipeline];
                [encoder setTexture:y_plane atIndex:0];
                [encoder setTexture:uv_plane atIndex:1];
                [encoder setTexture:bgra atIndex:2];
                [encoder setBytes:&color length:sizeof(color) atIndex:0];
                [encoder dispatchThreadgroups:MTLSizeMake((width + 15) / 16, (height + 7) / 8, 1)
                        threadsPerThreadgroup:MTLSizeMake(16, 8, 1)];
                [encoder endEncoding];
                [command commit];
                [command waitUntilCompleted];
                if (command.status == MTLCommandBufferStatusCompleted)
                    ok = blit(_scratch, x, y, w, h, probe);
            }
        }
        if (uv_tex) CFRelease(uv_tex);
        if (y_tex) CFRelease(y_tex);
        CVMetalTextureCacheFlush(_cache, 0);
        return ok;
    }
}
@end

static RcrMetalVideo *metal_video(void) {
    static RcrMetalVideo *metal;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ metal = [RcrMetalVideo new]; });
    return metal;
}

uint8_t rcr_macos_video_present_probe(void) {
    @autoreleasepool {
        if (!can_blit()) return 0;
        CVPixelBufferRef bgra = new_surface(kCVPixelFormatType_32BGRA, 32, 32);
        if (!bgra) return 0;
        const bool supported = blit(bgra, 0, 0, 16, 16, true);
        CVPixelBufferRelease(bgra);
        if (!supported) return 0;

        RcrMetalVideo *metal = metal_video();
        if (!metal) return RcrBgra;
        const OSType nv12_formats[] = {kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                                       kCVPixelFormatType_420YpCbCr8BiPlanarFullRange};
        for (size_t i = 0; i < sizeof(nv12_formats) / sizeof(nv12_formats[0]); ++i) {
            CVPixelBufferRef nv12 = new_surface(nv12_formats[i], 32, 32);
            if (!nv12) return RcrBgra;
            const bool ok = [metal blitNv12:nv12 x:0 y:0 width:16 height:16 probe:true];
            CVPixelBufferRelease(nv12);
            if (!ok) return RcrBgra;
        }
        return RcrBgra | RcrNv12;
    }
}

bool rcr_macos_video_present_draw(CVPixelBufferRef pixels, uint8_t format,
                                  int32_t x, int32_t y, int32_t w, int32_t h) {
    @autoreleasepool {
        if (!pixels || w <= 0 || h <= 0 || !can_blit()) return false;
        if (format == RcrBgra) return blit(pixels, x, y, w, h, false);
        if (format == RcrNv12)
            return [metal_video() blitNv12:pixels x:x y:y width:w height:h probe:false];
        return false;
    }
}
