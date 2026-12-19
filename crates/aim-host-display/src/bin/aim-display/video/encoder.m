// The Apple SDK boundary for a subscriber. A frame holds one credit from
// before Metal renders it until its last compressed byte reaches the socket.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdatomic.h>
#include <sys/socket.h>
#include <unistd.h>

#define KEY(value) ((__bridge NSString *)(value))

enum { frameLimit = 3 };
static const uint8_t startCode[] = {0, 0, 0, 1};

@interface AIMVideoEncoder : NSObject {
@public
    VTCompressionSessionRef session;
    CVPixelBufferPoolRef pool;
    CVMetalTextureCacheRef textures;
    NSDictionary *threshold;
    dispatch_semaphore_t credits;
    dispatch_queue_t encodeQueue;
    dispatch_queue_t writeQueue;
    int socketFD;
    atomic_bool stopped;
    atomic_bool retryKey;
    // Only the encode queue writes these two fields.
    uint64_t submission;
    int64_t lastPTS;
    atomic_uint_fast64_t hardwareDrops;
    atomic_uint_fast64_t written;
}
- (void)stop;
@end

@interface AIMVideoFrame : NSObject {
@public
    AIMVideoEncoder *encoder;
    CVPixelBufferRef pixels;
    CVMetalTextureRef image;
}
@end

@implementation AIMVideoFrame
- (void)dealloc {
    if (image) CFRelease(image);
    if (pixels) CFRelease(pixels);
    dispatch_semaphore_signal(encoder->credits);
}
@end

@implementation AIMVideoEncoder
- (void)stop {
    if (!atomic_exchange(&stopped, true)) shutdown(socketFD, SHUT_RDWR);
}
- (void)dealloc {
    if (session) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
    }
    if (textures) CFRelease(textures);
    if (pool) CFRelease(pool);
    if (socketFD >= 0) close(socketFD);
}
@end

static CVReturn acquireSurface(AIMVideoEncoder *encoder, CVPixelBufferRef *pixels, CVMetalTextureRef *image) {
    CVReturn status = CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(NULL, encoder->pool,
        (__bridge CFDictionaryRef)encoder->threshold, pixels);
    if (status) return status;
    return CVMetalTextureCacheCreateTextureFromImage(NULL, encoder->textures, *pixels,
        NULL, MTLPixelFormatBGRA8Unorm, CVPixelBufferGetWidth(*pixels),
        CVPixelBufferGetHeight(*pixels), 0, image);
}

// Allocate and wrap the distinct surfaces during negotiation, off the
// compositor thread. Core Video reuses them after both GPU and VT release.
static CVReturn prepareSurfaces(AIMVideoEncoder *encoder) {
    CVPixelBufferRef pixels[frameLimit] = {};
    CVMetalTextureRef images[frameLimit] = {};
    CVReturn status = kCVReturnSuccess;
    for (int i = 0; i < frameLimit && !status; ++i)
        status = acquireSurface(encoder, &pixels[i], &images[i]);
    for (int i = 0; i < frameLimit; ++i) {
        if (images[i]) CFRelease(images[i]);
        if (pixels[i]) CFRelease(pixels[i]);
    }
    return status;
}

// Take ownership of fd on every path. The Rust listener still owns a separate
// descriptor for the read side. It installs this encoder only after setup.
void *aim_video_create(id<MTLDevice> device, uint32_t width, uint32_t height,
                       uint32_t fps, uint32_t bitrate, int fd, int32_t *status) {
    @autoreleasepool {
        AIMVideoEncoder *encoder = [AIMVideoEncoder new];
        encoder->socketFD = fd;
        atomic_init(&encoder->stopped, false);
        atomic_init(&encoder->retryKey, false);
        atomic_init(&encoder->written, 0);
        atomic_init(&encoder->hardwareDrops, 0);
        encoder->credits = dispatch_semaphore_create(frameLimit);
        dispatch_queue_attr_t queue = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0);
        queue = dispatch_queue_attr_make_with_autorelease_frequency(queue, DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM);
        encoder->encodeQueue = dispatch_queue_create("dev.aim.video.encode", queue);
        encoder->writeQueue = dispatch_queue_create("dev.aim.video.write", queue);
        encoder->threshold = @{ KEY(kCVPixelBufferPoolAllocationThresholdKey): @(frameLimit) };
        if (@available(macOS 12.0, *)) {
            NSDictionary *spec = @{
                KEY(kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder): @YES,
                KEY(kVTVideoEncoderSpecification_EnableLowLatencyRateControl): @YES,
            };
            NSDictionary *attrs = @{
                KEY(kCVPixelBufferPixelFormatTypeKey): @(kCVPixelFormatType_32BGRA),
                KEY(kCVPixelBufferWidthKey): @(width),
                KEY(kCVPixelBufferHeightKey): @(height),
                KEY(kCVPixelBufferMetalCompatibilityKey): @YES,
                KEY(kCVPixelBufferIOSurfacePropertiesKey): @{},
                KEY(kCVBufferPropagatedAttachmentsKey): @{
                    KEY(kCVImageBufferColorPrimariesKey): KEY(kCVImageBufferColorPrimaries_ITU_R_709_2),
                    KEY(kCVImageBufferTransferFunctionKey): KEY(kCVImageBufferTransferFunction_sRGB),
                    KEY(kCVImageBufferYCbCrMatrixKey): KEY(kCVImageBufferYCbCrMatrix_ITU_R_709_2),
                },
            };
            *status = VTCompressionSessionCreate(NULL, width, height, kCMVideoCodecType_H264,
                (__bridge CFDictionaryRef)spec, (__bridge CFDictionaryRef)attrs, NULL,
                NULL, NULL, &encoder->session);
            if (*status) return NULL;
            NSDictionary *properties = @{
                KEY(kVTCompressionPropertyKey_ProfileLevel): KEY(kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel),
                KEY(kVTCompressionPropertyKey_ColorPrimaries): KEY(kCVImageBufferColorPrimaries_ITU_R_709_2),
                KEY(kVTCompressionPropertyKey_TransferFunction): KEY(kCVImageBufferTransferFunction_sRGB),
                KEY(kVTCompressionPropertyKey_YCbCrMatrix): KEY(kCVImageBufferYCbCrMatrix_ITU_R_709_2),
                KEY(kVTCompressionPropertyKey_RealTime): @YES,
                KEY(kVTCompressionPropertyKey_AllowFrameReordering): @NO,
                KEY(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality): @YES,
                KEY(kVTCompressionPropertyKey_ExpectedFrameRate): @(fps),
                KEY(kVTCompressionPropertyKey_AverageBitRate): @(bitrate),
                KEY(kVTCompressionPropertyKey_MaxKeyFrameInterval): @(fps * 2),
            };
            *status = VTSessionSetProperties(encoder->session, (__bridge CFDictionaryRef)properties);
            if (*status) return NULL;
            *status = VTCompressionSessionPrepareToEncodeFrames(encoder->session);
            if (*status) return NULL;
            NSDictionary *poolAttrs = @{ KEY(kCVPixelBufferPoolMinimumBufferCountKey): @(frameLimit) };
            *status = CVPixelBufferPoolCreate(NULL, (__bridge CFDictionaryRef)poolAttrs,
                (__bridge CFDictionaryRef)attrs, &encoder->pool);
            if (*status) return NULL;
            NSDictionary *usage = @{ KEY(kCVMetalTextureUsage): @(MTLTextureUsageRenderTarget) };
            *status = CVMetalTextureCacheCreate(NULL, NULL, device, (__bridge CFDictionaryRef)usage,
                &encoder->textures);
            if (*status) return NULL;
            *status = prepareSurfaces(encoder);
            if (*status) return NULL;
            return (__bridge_retained void *)encoder;
        }
        *status = kVTVideoEncoderNotAvailableNowErr;
        return NULL;
    }
}

void aim_video_close(void *handle) {
    AIMVideoEncoder *encoder = (__bridge_transfer AIMVideoEncoder *)handle;
    [encoder stop];
    // The listener has removed the subscription under the present lock.
    // Finish submissions, then callbacks, then writes, outside that lock.
    dispatch_sync(encoder->encodeQueue, ^{
        VTCompressionSessionCompleteFrames(encoder->session, kCMTimeInvalid);
        VTCompressionSessionInvalidate(encoder->session);
        CFRelease(encoder->session);
        encoder->session = NULL;
    });
    dispatch_sync(encoder->writeQueue, ^{});
    fprintf(stderr, "aim-display: video closed, %llu access units written, %llu hardware drops\n",
        (unsigned long long)atomic_load(&encoder->written),
        (unsigned long long)atomic_load(&encoder->hardwareDrops));
}

// CV hands a surface out again only after VideoToolbox has released its own
// reference. Both the pixel buffer pool and the whole pipeline are bounded.
void *aim_video_acquire(void *handle, void **texture) {
    @autoreleasepool {
        AIMVideoEncoder *encoder = (__bridge AIMVideoEncoder *)handle;
        if (atomic_load(&encoder->stopped) ||
            dispatch_semaphore_wait(encoder->credits, DISPATCH_TIME_NOW)) return NULL;
        AIMVideoFrame *frame = [AIMVideoFrame new];
        frame->encoder = encoder;
        CVReturn status = acquireSurface(encoder, &frame->pixels, &frame->image);
        if (status == kCVReturnWouldExceedAllocationThreshold) return NULL;
        if (status) {
            fprintf(stderr, "aim-display: video surface: %d\n", status);
            [encoder stop];
            return NULL;
        }
        *texture = (__bridge void *)CVMetalTextureGetTexture(frame->image);
        return (__bridge_retained void *)frame;
    }
}

static void packetHeader(NSMutableData *wire, uint64_t flagsAndPTS, size_t length) {
    uint64_t pts = CFSwapInt64HostToBig(flagsAndPTS);
    uint32_t size = CFSwapInt32HostToBig((uint32_t)length);
    [wire appendBytes:&pts length:sizeof(pts)];
    [wire appendBytes:&size length:sizeof(size)];
}

// scrcpy v4 carries one Annex B access unit per packet. Only compressed
// bytes cross the CPU. The pixel buffers are never mapped or read here.
static NSData *packSample(CMSampleBufferRef sample, uint64_t pts) {
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!format || !block) return nil;
    size_t count = 0;
    int prefix = 0;
    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, 0, NULL, NULL, &count, &prefix)
            || prefix < 1 || prefix > 4) return nil;
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    bool key = ![attachments.firstObject[KEY(kCMSampleAttachmentKey_NotSync)] boolValue];
    size_t length = CMBlockBufferGetDataLength(block);
    if (!length || length > 16 * 1024 * 1024) return nil;
    NSMutableData *wire = [NSMutableData dataWithCapacity:length + 256];
    if (key) {
        NSMutableData *config = [NSMutableData data];
        for (size_t i = 0; i < count; ++i) {
            const uint8_t *bytes;
            size_t size;
            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &bytes, &size,
                    NULL, NULL)) return nil;
            [config appendBytes:startCode length:sizeof(startCode)];
            [config appendBytes:bytes length:size];
        }
        packetHeader(wire, UINT64_C(1) << 62, config.length);
        [wire appendData:config];
    }
    size_t header = wire.length;
    packetHeader(wire, pts | (key ? UINT64_C(1) << 61 : 0), 0);
    for (size_t at = 0; at < length;) {
        uint8_t sizeBytes[4] = {0};
        if ((size_t)prefix > length - at ||
            CMBlockBufferCopyDataBytes(block, at, prefix, sizeBytes + 4 - prefix)) return nil;
        uint32_t size;
        memcpy(&size, sizeBytes, sizeof(size));
        size = CFSwapInt32BigToHost(size);
        at += prefix;
        if (!size || size > length - at) return nil;
        [wire appendBytes:startCode length:sizeof(startCode)];
        size_t dest = wire.length;
        [wire increaseLengthBy:size];
        if (CMBlockBufferCopyDataBytes(block, at, size, (uint8_t *)wire.mutableBytes + dest)) return nil;
        at += size;
    }
    size_t lengthOnWire = wire.length - header - 12;
    if (lengthOnWire > 16 * 1024 * 1024) return nil;
    uint32_t size = CFSwapInt32HostToBig((uint32_t)lengthOnWire);
    memcpy((uint8_t *)wire.mutableBytes + header + 8, &size, sizeof(size));
    return wire;
}

static bool writeSample(int fd, CMSampleBufferRef sample, uint64_t pts) {
    NSData *data = packSample(sample, pts);
    if (!data) {
        fprintf(stderr, "aim-display: invalid H.264 sample from VideoToolbox\n");
        return false;
    }
    const uint8_t *bytes = data.bytes;
    for (size_t offset = 0; offset < data.length;) {
        ssize_t n = send(fd, bytes + offset, data.length - offset, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        offset += (size_t)n;
    }
    return true;
}

// Runs on the encode queue. A dropped input has no place in the H.264
// dependency chain. Releasing its lease lets later real frames use the slot.
static void encodeFrame(AIMVideoFrame *frame, int64_t timestamp, bool requestKey) {
    AIMVideoEncoder *encoder = frame->encoder;
    if (atomic_load(&encoder->stopped)) return;
    bool retry = atomic_exchange(&encoder->retryKey, false);
    bool forceKey = requestKey || retry;
    uint64_t sequence = ++encoder->submission;
    int64_t pts = MAX(timestamp, encoder->lastPTS + 1);
    encoder->lastPTS = pts;
    NSDictionary *options = forceKey ? @{ KEY(kVTEncodeFrameOptionKey_ForceKeyFrame): @YES } : nil;
    OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(encoder->session,
        frame->pixels, CMTimeMake(pts, 1000000), kCMTimeInvalid,
        (__bridge CFDictionaryRef)options, NULL,
        ^(OSStatus result, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
            if (atomic_load(&encoder->stopped)) return;
            if (!result && (flags & kVTEncodeInfo_FrameDropped)) {
                atomic_fetch_add(&encoder->hardwareDrops, 1);
                if (forceKey) {
                    atomic_store(&encoder->retryKey, true);
                    // New presents pick up the request. If the screen stopped
                    // on this frame, retry its still-leased surface once due.
                    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 33 * NSEC_PER_MSEC),
                        encoder->encodeQueue, ^{
                            if (encoder->submission == sequence && atomic_load(&encoder->retryKey))
                                encodeFrame(frame, pts + 33000, true);
                        });
                }
                return;
            }
            if (result || !sample) {
                fprintf(stderr, "aim-display: video output: %d (flags %u)\n", result, flags);
                [encoder stop];
                return;
            }
            CFRetain(sample);
            dispatch_async(encoder->writeQueue, ^{
                @autoreleasepool {
                    if (!atomic_load(&encoder->stopped)) {
                        if (writeSample(frame->encoder->socketFD, sample, pts))
                            atomic_fetch_add(&encoder->written, 1);
                        else
                            [encoder stop];
                    }
                    CFRelease(sample);
                }
            });
        });
    if (status) {
        fprintf(stderr, "aim-display: video encode: %d\n", status);
        [encoder stop];
    }
}

void aim_video_finish(void *handle, int64_t pts, bool forceKey, bool rendered) {
    AIMVideoFrame *frame = (__bridge AIMVideoFrame *)handle;
    if (!rendered) {
        [frame->encoder stop];
        return;
    }
    dispatch_async(frame->encoder->encodeQueue, ^{
        encodeFrame(frame, pts, forceKey);
    });
}
