// Loads the built RemoteMacAudio.driver the way coreaudiod would and exercises its whole interface:
// object model, every property, and the feed → microphone audio path. Lets the driver be verified
// without installing it into /Library/Audio/Plug-Ins/HAL.
//
//   usage: driver_harness <path to RemoteMacAudio.driver/Contents/MacOS/RemoteMacAudio>

#include <CoreAudio/AudioHardware.h>
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <dlfcn.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int gFailures = 0;
static int gChecks = 0;
#define CHECK(cond, ...) do { ++gChecks; if (!(cond)) { ++gFailures; printf("  FAIL: "); printf(__VA_ARGS__); printf("\n"); } } while (0)

// Minimal host: the driver may call back into any of these.
static OSStatus Host_PropertiesChanged(AudioServerPlugInHostRef h, AudioObjectID o, UInt32 n, const AudioObjectPropertyAddress a[]) { (void)h; (void)o; (void)n; (void)a; return 0; }
static OSStatus Host_CopyFromStorage(AudioServerPlugInHostRef h, CFStringRef k, CFPropertyListRef *d) { (void)h; (void)k; if (d) *d = NULL; return 0; }
static OSStatus Host_WriteToStorage(AudioServerPlugInHostRef h, CFStringRef k, CFPropertyListRef d) { (void)h; (void)k; (void)d; return 0; }
static OSStatus Host_DeleteFromStorage(AudioServerPlugInHostRef h, CFStringRef k) { (void)h; (void)k; return 0; }
static OSStatus Host_RequestDeviceConfigurationChange(AudioServerPlugInHostRef h, AudioObjectID o, UInt64 a, void *i) { (void)h; (void)o; (void)a; (void)i; return 0; }
static AudioServerPlugInHostInterface gHost = { Host_PropertiesChanged, Host_CopyFromStorage, Host_WriteToStorage, Host_DeleteFromStorage, Host_RequestDeviceConfigurationChange };

enum { kPlugIn = 1, kMicDevice = 2, kMicStream = 3, kFeedDevice = 4, kFeedStream = 5 };

static AudioServerPlugInDriverRef D;

static const char *FourCC(UInt32 v, char out[5]) {
    out[0] = (char)(v >> 24); out[1] = (char)(v >> 16); out[2] = (char)(v >> 8); out[3] = (char)v; out[4] = 0;
    for (int i = 0; i < 4; ++i) if (out[i] < 32 || out[i] > 126) out[i] = '?';
    return out;
}

static OSStatus Get(AudioObjectID obj, UInt32 selector, UInt32 scope, void *out, UInt32 size, UInt32 *outSize) {
    AudioObjectPropertyAddress a = { selector, scope, kAudioObjectPropertyElementMain };
    return (*D)->GetPropertyData(D, obj, 0, &a, 0, NULL, size, outSize, out);
}

static UInt32 GetU32(AudioObjectID obj, UInt32 selector, UInt32 scope) {
    UInt32 v = 0xDEADBEEF, size = 0;
    OSStatus s = Get(obj, selector, scope, &v, sizeof(v), &size);
    char cc[5];
    CHECK(s == 0 && size == sizeof(v), "object %u '%s' as UInt32 → status %d size %u", obj, FourCC(selector, cc), (int)s, size);
    return v;
}

static void GetString(AudioObjectID obj, UInt32 selector, char *out, size_t outLen) {
    CFStringRef str = NULL;
    UInt32 size = 0;
    OSStatus s = Get(obj, selector, kAudioObjectPropertyScopeGlobal, &str, sizeof(str), &size);
    out[0] = 0;
    char cc[5];
    CHECK(s == 0 && str != NULL, "object %u '%s' as string → status %d", obj, FourCC(selector, cc), (int)s);
    if (str) { CFStringGetCString(str, out, (CFIndex)outLen, kCFStringEncodingUTF8); CFRelease(str); }
}

// Every selector coreaudiod and clients commonly ask for. For each one the driver claims to have,
// size and data queries must agree and succeed; for the rest, queries must fail cleanly.
static const UInt32 kSelectors[] = {
    kAudioObjectPropertyBaseClass, kAudioObjectPropertyClass, kAudioObjectPropertyOwner, kAudioObjectPropertyName,
    kAudioObjectPropertyModelName, kAudioObjectPropertyManufacturer, kAudioObjectPropertyElementName, kAudioObjectPropertyOwnedObjects,
    kAudioObjectPropertyIdentify, kAudioObjectPropertySerialNumber, kAudioObjectPropertyFirmwareVersion, kAudioObjectPropertyControlList,
    kAudioPlugInPropertyBundleID, kAudioPlugInPropertyDeviceList, kAudioPlugInPropertyTranslateUIDToDevice, kAudioPlugInPropertyBoxList,
    kAudioPlugInPropertyTranslateUIDToBox, kAudioPlugInPropertyClockDeviceList, kAudioPlugInPropertyTranslateUIDToClockDevice,
    kAudioPlugInPropertyResourceBundle,
    kAudioDevicePropertyDeviceUID, kAudioDevicePropertyModelUID, kAudioDevicePropertyTransportType, kAudioDevicePropertyRelatedDevices,
    kAudioDevicePropertyClockDomain, kAudioDevicePropertyDeviceIsAlive, kAudioDevicePropertyDeviceIsRunning,
    kAudioDevicePropertyDeviceIsRunningSomewhere, kAudioDevicePropertyDeviceCanBeDefaultDevice, kAudioDevicePropertyDeviceCanBeDefaultSystemDevice,
    kAudioDevicePropertyLatency, kAudioDevicePropertyStreams, kAudioDevicePropertySafetyOffset, kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertyAvailableNominalSampleRates, kAudioDevicePropertyIcon, kAudioDevicePropertyIsHidden,
    kAudioDevicePropertyPreferredChannelsForStereo, kAudioDevicePropertyPreferredChannelLayout, kAudioDevicePropertyZeroTimeStampPeriod,
    kAudioDevicePropertyClockAlgorithm, kAudioDevicePropertyClockIsStable, kAudioDevicePropertyConfigurationApplication,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyBufferFrameSizeRange, kAudioDevicePropertyHogMode,
    kAudioStreamPropertyIsActive, kAudioStreamPropertyDirection, kAudioStreamPropertyTerminalType, kAudioStreamPropertyStartingChannel,
    kAudioStreamPropertyLatency, kAudioStreamPropertyVirtualFormat, kAudioStreamPropertyPhysicalFormat,
    kAudioStreamPropertyAvailableVirtualFormats, kAudioStreamPropertyAvailablePhysicalFormats,
    'rmxx', // nonsense
};
static const UInt32 kScopes[] = { kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput };

static void SweepProperties(void) {
    printf("property sweep\n");
    int present = 0;
    for (AudioObjectID obj = 0; obj <= 7; ++obj) {
        for (size_t i = 0; i < sizeof(kSelectors) / sizeof(kSelectors[0]); ++i) {
            for (size_t s = 0; s < 3; ++s) {
                AudioObjectPropertyAddress a = { kSelectors[i], kScopes[s], kAudioObjectPropertyElementMain };
                char cc[5];
                FourCC(a.mSelector, cc);
                Boolean has = (*D)->HasProperty(D, obj, 0, &a);
                UInt32 size = 0xFFFFFFFF;
                // Qualifier for the translate-UID properties.
                CFStringRef uid = CFSTR("RemoteMacMicrophone_UID");
                bool needsQualifier = a.mSelector == kAudioPlugInPropertyTranslateUIDToDevice || a.mSelector == kAudioPlugInPropertyTranslateUIDToBox
                    || a.mSelector == kAudioPlugInPropertyTranslateUIDToClockDevice;
                UInt32 qSize = needsQualifier ? sizeof(uid) : 0;
                const void *q = needsQualifier ? &uid : NULL;
                OSStatus sizeStatus = (*D)->GetPropertyDataSize(D, obj, 0, &a, qSize, q, &size);
                if (!has) {
                    CHECK(sizeStatus != 0, "object %u '%s': not present but size query succeeded", obj, cc);
                    UInt8 scratch[64];
                    UInt32 got = 0;
                    CHECK((*D)->GetPropertyData(D, obj, 0, &a, qSize, q, sizeof(scratch), &got, scratch) != 0, "object %u '%s': not present but data query succeeded", obj, cc);
                    continue;
                }
                ++present;
                CHECK(obj >= kPlugIn && obj <= kFeedStream, "object %u should not exist but has '%s'", obj, cc);
                CHECK(sizeStatus == 0 && size != 0xFFFFFFFF && size <= 4096, "object %u '%s': size query → %d, size %u", obj, cc, (int)sizeStatus, size);
                if (sizeStatus != 0 || size > 4096) continue;
                UInt8 *data = calloc(1, size + 16);
                memset(data + size, 0xA5, 16); // guard
                UInt32 got = 0xFFFFFFFF;
                OSStatus dataStatus = (*D)->GetPropertyData(D, obj, 0, &a, qSize, q, size, &got, data);
                CHECK(dataStatus == 0, "object %u '%s': data query → %d (size %u)", obj, cc, (int)dataStatus, size);
                CHECK(got <= size, "object %u '%s': wrote %u bytes into %u", obj, cc, got, size);
                bool guardOK = true;
                for (int g = 0; g < 16; ++g) if (data[size + g] != 0xA5) guardOK = false;
                CHECK(guardOK, "object %u '%s': wrote past the end of the buffer", obj, cc);
                // Asking with too small a buffer must fail, not overrun (list properties may legitimately truncate).
                if (size >= 4) {
                    UInt8 tiny[1] = { 0x5A };
                    UInt32 tinyGot = 0;
                    (void)(*D)->GetPropertyData(D, obj, 0, &a, qSize, q, 0, &tinyGot, tiny);
                    CHECK(tiny[0] == 0x5A && tinyGot == 0, "object %u '%s': wrote into a zero-length buffer", obj, cc);
                }
                Boolean settable = true;
                CHECK((*D)->IsPropertySettable(D, obj, 0, &a, &settable) == 0, "object %u '%s': IsPropertySettable failed", obj, cc);
                free(data);
            }
        }
    }
    printf("  %d property/scope combinations present and consistent\n", present);
}

static void DescribeObjects(void) {
    printf("object model\n");
    AudioObjectID devices[8] = { 0 };
    UInt32 size = 0;
    CHECK(Get(kPlugIn, kAudioPlugInPropertyDeviceList, kAudioObjectPropertyScopeGlobal, devices, sizeof(devices), &size) == 0, "device list");
    CHECK(size == 2 * sizeof(AudioObjectID) && devices[0] == kMicDevice && devices[1] == kFeedDevice, "expected devices [2,4], got %u bytes [%u,%u]", size, devices[0], devices[1]);

    for (int i = 0; i < 2; ++i) {
        AudioObjectID dev = i == 0 ? kMicDevice : kFeedDevice;
        char name[128], uid[128];
        GetString(dev, kAudioObjectPropertyName, name, sizeof(name));
        GetString(dev, kAudioDevicePropertyDeviceUID, uid, sizeof(uid));
        UInt32 hidden = GetU32(dev, kAudioDevicePropertyIsHidden, kAudioObjectPropertyScopeGlobal);
        UInt32 defIn = GetU32(dev, kAudioDevicePropertyDeviceCanBeDefaultDevice, kAudioObjectPropertyScopeInput);
        UInt32 defOut = GetU32(dev, kAudioDevicePropertyDeviceCanBeDefaultDevice, kAudioObjectPropertyScopeOutput);
        UInt32 sysOut = GetU32(dev, kAudioDevicePropertyDeviceCanBeDefaultSystemDevice, kAudioObjectPropertyScopeOutput);
        Float64 rate = 0;
        CHECK(Get(dev, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &rate, sizeof(rate), &size) == 0 && rate == 48000.0, "sample rate %.0f", rate);
        AudioObjectID inStreams[4] = { 0 }, outStreams[4] = { 0 };
        UInt32 inSize = 0, outSize = 0;
        Get(dev, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput, inStreams, sizeof(inStreams), &inSize);
        Get(dev, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeOutput, outStreams, sizeof(outStreams), &outSize);
        printf("  device %u \"%s\" uid=%s hidden=%u defaultInput=%u defaultOutput=%u systemOutput=%u inputStreams=%u outputStreams=%u\n",
               dev, name, uid, hidden, defIn, defOut, sysOut, inSize / 4, outSize / 4);
        if (dev == kMicDevice) {
            CHECK(strcmp(name, "RemoteMac Microphone") == 0 && strcmp(uid, "RemoteMacMicrophone_UID") == 0, "mic identity");
            CHECK(hidden == 0 && defIn == 1 && defOut == 0, "mic must be visible, selectable as input, never an output");
            CHECK(inSize == 4 && inStreams[0] == kMicStream && outSize == 0, "mic has exactly one input stream");
        } else {
            CHECK(strcmp(uid, "RemoteMacMicFeed_UID") == 0, "feed identity");
            CHECK(hidden == 1 && defIn == 0 && defOut == 0 && sysOut == 0, "feed must be hidden and never become a default device");
            CHECK(outSize == 4 && outStreams[0] == kFeedStream && inSize == 0, "feed has exactly one output stream");
        }
        AudioObjectID stream = dev == kMicDevice ? kMicStream : kFeedStream;
        UInt32 direction = GetU32(stream, kAudioStreamPropertyDirection, kAudioObjectPropertyScopeGlobal);
        CHECK(direction == (dev == kMicDevice ? 1u : 0u), "stream %u direction %u", stream, direction);
        AudioStreamBasicDescription f;
        memset(&f, 0, sizeof(f));
        CHECK(Get(stream, kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal, &f, sizeof(f), &size) == 0, "stream format");
        CHECK(f.mSampleRate == 48000.0 && f.mChannelsPerFrame == 2 && f.mBitsPerChannel == 32 && f.mFormatID == kAudioFormatLinearPCM
              && (f.mFormatFlags & kAudioFormatFlagIsFloat) && f.mBytesPerFrame == 8, "stream %u format should be 48 kHz stereo Float32", stream);
    }

    // The app finds devices by UID.
    CFStringRef uid = CFSTR("RemoteMacMicFeed_UID");
    AudioObjectPropertyAddress a = { kAudioPlugInPropertyTranslateUIDToDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    AudioObjectID found = 0;
    CHECK((*D)->GetPropertyData(D, kPlugIn, 0, &a, sizeof(uid), &uid, sizeof(found), &size, &found) == 0 && found == kFeedDevice, "UID → device translation gave %u", found);
    uid = CFSTR("nope");
    found = 99;
    (*D)->GetPropertyData(D, kPlugIn, 0, &a, sizeof(uid), &uid, sizeof(found), &size, &found);
    CHECK(found == kAudioObjectUnknown, "unknown UID should translate to no device, got %u", found);
}

static void Cycle(AudioObjectID device, AudioObjectID stream, UInt32 op, int64_t sampleTime, Float32 *buffer, UInt32 frames) {
    AudioServerPlugInIOCycleInfo info;
    memset(&info, 0, sizeof(info));
    info.mInputTime.mSampleTime = (Float64)sampleTime;
    info.mOutputTime.mSampleTime = (Float64)sampleTime;
    info.mCurrentTime.mSampleTime = (Float64)sampleTime;
    CHECK((*D)->BeginIOOperation(D, device, 1, op, frames, &info) == 0, "BeginIOOperation");
    CHECK((*D)->DoIOOperation(D, device, stream, 1, op, frames, &info, buffer, NULL) == 0, "DoIOOperation");
    CHECK((*D)->EndIOOperation(D, device, 1, op, frames, &info) == 0, "EndIOOperation");
}

static Float32 Tone(int64_t t, int ch) { return (Float32)sin((double)t * 0.01 + ch) * 0.5f; }

static void TestAudioPath(void) {
    printf("audio path (feed → microphone)\n");
    enum { N = 512 };
    Float32 out[N * 2], in[N * 2];

    UInt32 running = GetU32(kMicDevice, kAudioDevicePropertyDeviceIsRunning, kAudioObjectPropertyScopeGlobal);
    CHECK(running == 0, "mic should not be running before StartIO");
    CHECK((*D)->StartIO(D, kMicDevice, 1) == 0, "StartIO mic");
    CHECK(GetU32(kMicDevice, kAudioDevicePropertyDeviceIsRunning, kAudioObjectPropertyScopeGlobal) == 1, "mic should report running (this is how the app knows an app is listening)");
    CHECK(GetU32(kFeedDevice, kAudioDevicePropertyDeviceIsRunning, kAudioObjectPropertyScopeGlobal) == 0, "feed should not be running yet");

    // Nothing fed yet: silence, not garbage.
    for (int i = 0; i < N * 2; ++i) in[i] = 7.0f;
    Cycle(kMicDevice, kMicStream, kAudioServerPlugInIOOperationReadInput, 4096, in, N);
    int nonzero = 0;
    for (int i = 0; i < N * 2; ++i) if (in[i] != 0.0f) ++nonzero;
    CHECK(nonzero == 0, "mic with no feed must be silent (%d non-zero samples)", nonzero);

    CHECK((*D)->StartIO(D, kFeedDevice, 2) == 0, "StartIO feed");

    // Both devices must run on one clock, or audio would drift between them.
    Float64 micSample = 0, feedSample = 0;
    UInt64 micHost = 0, feedHost = 0, seedA = 0, seedB = 0;
    CHECK((*D)->GetZeroTimeStamp(D, kMicDevice, 1, &micSample, &micHost, &seedA) == 0, "zero timestamp mic");
    CHECK((*D)->GetZeroTimeStamp(D, kFeedDevice, 2, &feedSample, &feedHost, &seedB) == 0, "zero timestamp feed");
    CHECK(fabs(micSample - feedSample) <= 16384 && seedA == seedB, "devices disagree about time (%.0f vs %.0f)", micSample, feedSample);
    CHECK(fmod(micSample, 16384) == 0, "zero timestamps should land on period boundaries");

    // Steady state: the feed writes ahead, the mic reads a little behind — exactly what was written.
    int64_t base = 1000000;
    int mismatches = 0, compared = 0;
    for (int cycle = 0; cycle < 400; ++cycle) { // ~4.3 s: wraps the ring several times
        int64_t wt = base + (int64_t)cycle * N;
        for (int i = 0; i < N; ++i) { out[i * 2] = Tone(wt + i, 0); out[i * 2 + 1] = Tone(wt + i, 1); }
        Cycle(kFeedDevice, kFeedStream, kAudioServerPlugInIOOperationWriteMix, wt, out, N);
        int64_t rt = wt - 2 * N; // input time trails output time
        Cycle(kMicDevice, kMicStream, kAudioServerPlugInIOOperationReadInput, rt, in, N);
        if (cycle < 2) continue; // before the first write reaches the read position
        for (int i = 0; i < N; ++i) {
            ++compared;
            if (in[i * 2] != Tone(rt + i, 0) || in[i * 2 + 1] != Tone(rt + i, 1)) ++mismatches;
        }
    }
    CHECK(mismatches == 0, "%d of %d frames differed between feed and microphone", mismatches, compared);
    printf("  %d frames compared bit-exact\n", compared);

    // The feed stalls and resumes later: the gap must read as silence, never as audio from a second ago.
    int64_t resume = base + 400 * N + 3000;
    for (int i = 0; i < N * 2; ++i) out[i] = 0.25f;
    Cycle(kFeedDevice, kFeedStream, kAudioServerPlugInIOOperationWriteMix, resume, out, N);
    Cycle(kMicDevice, kMicStream, kAudioServerPlugInIOOperationReadInput, resume - N, in, N);
    nonzero = 0;
    for (int i = 0; i < N * 2; ++i) if (in[i] != 0.0f) ++nonzero;
    CHECK(nonzero == 0, "gap after a feed stall must be silent (%d non-zero samples)", nonzero);
    Cycle(kMicDevice, kMicStream, kAudioServerPlugInIOOperationReadInput, resume, in, N);
    nonzero = 0;
    for (int i = 0; i < N * 2; ++i) if (in[i] != 0.25f) ++nonzero;
    CHECK(nonzero == 0, "audio after the stall should come through (%d wrong samples)", nonzero);

    // Reading far in the future or the distant past: silence.
    Cycle(kMicDevice, kMicStream, kAudioServerPlugInIOOperationReadInput, resume + 10000000, in, N);
    nonzero = 0;
    for (int i = 0; i < N * 2; ++i) if (in[i] != 0.0f) ++nonzero;
    CHECK(nonzero == 0, "future read must be silent");
    Cycle(kMicDevice, kMicStream, kAudioServerPlugInIOOperationReadInput, 0, in, N);
    nonzero = 0;
    for (int i = 0; i < N * 2; ++i) if (in[i] != 0.0f) ++nonzero;
    CHECK(nonzero == 0, "stale read must be silent");

    // Wrong pairings are refused rather than acted on.
    AudioServerPlugInIOCycleInfo info;
    memset(&info, 0, sizeof(info));
    CHECK((*D)->DoIOOperation(D, kMicDevice, kFeedStream, 1, kAudioServerPlugInIOOperationReadInput, N, &info, in, NULL) != 0, "mismatched stream should be rejected");
    Boolean will = true, inPlace = false;
    CHECK((*D)->WillDoIOOperation(D, kMicDevice, 1, kAudioServerPlugInIOOperationWriteMix, &will, &inPlace) == 0 && !will, "mic must not accept output");
    CHECK((*D)->WillDoIOOperation(D, kFeedDevice, 2, kAudioServerPlugInIOOperationReadInput, &will, &inPlace) == 0 && !will, "feed must not provide input");
    CHECK((*D)->WillDoIOOperation(D, kMicDevice, 1, kAudioServerPlugInIOOperationReadInput, &will, &inPlace) == 0 && will, "mic provides input");
    CHECK((*D)->WillDoIOOperation(D, kFeedDevice, 2, kAudioServerPlugInIOOperationWriteMix, &will, &inPlace) == 0 && will, "feed accepts output");

    CHECK((*D)->StopIO(D, kMicDevice, 1) == 0, "StopIO mic");
    CHECK((*D)->StopIO(D, kFeedDevice, 2) == 0, "StopIO feed");
    CHECK(GetU32(kMicDevice, kAudioDevicePropertyDeviceIsRunning, kAudioObjectPropertyScopeGlobal) == 0, "mic should stop reporting running");
    CHECK((*D)->StopIO(D, kMicDevice, 1) != 0, "unbalanced StopIO should be an error, not underflow");
    CHECK((*D)->StartIO(D, 99, 1) != 0, "StartIO on a bogus device should fail");
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: %s <driver binary>\n", argv[0]); return 2; }
    void *lib = dlopen(argv[1], RTLD_NOW);
    if (!lib) { fprintf(stderr, "cannot load %s: %s\n", argv[1], dlerror()); return 2; }
    void *(*create)(CFAllocatorRef, CFUUIDRef) = dlsym(lib, "RemoteMacAudio_Create");
    if (!create) { fprintf(stderr, "factory function RemoteMacAudio_Create not exported\n"); return 2; }

    printf("factory\n");
    CHECK(create(NULL, kAudioServerPlugInDriverInterfaceUUID) == NULL, "factory should refuse an unknown plug-in type");
    void *raw = create(NULL, kAudioServerPlugInTypeUUID);
    CHECK(raw != NULL, "factory returned nothing for the audio server plug-in type");
    if (!raw) return 1;
    D = NULL;
    AudioServerPlugInDriverRef asUnknown = (AudioServerPlugInDriverRef)raw;
    HRESULT qi = (*asUnknown)->QueryInterface(asUnknown, CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID), (LPVOID *)&D);
    CHECK(qi == 0 && D != NULL, "QueryInterface for the driver interface failed (%d)", (int)qi);
    if (!D) return 1;
    void *bogus = NULL;
    CHECK((*asUnknown)->QueryInterface(asUnknown, CFUUIDGetUUIDBytes(kAudioServerPlugInTypeUUID), &bogus) != 0, "QueryInterface should refuse other interfaces");
    CHECK((*D)->AddRef(D) >= 2 && (*D)->Release(D) >= 1, "reference counting");

    static AudioServerPlugInHostInterface *hostPtr = &gHost;
    CHECK((*D)->Initialize(D, (AudioServerPlugInHostRef)hostPtr) == 0, "Initialize");

    DescribeObjects();
    SweepProperties();
    TestAudioPath();

    printf("%d checks, %d failures\n", gChecks, gFailures);
    printf(gFailures == 0 ? "driver harness: PASS\n" : "driver harness: FAIL\n");
    return gFailures == 0 ? 0 : 1;
}
