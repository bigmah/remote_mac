// RemoteMacAudio — a tiny Core Audio server plug-in (HAL driver) that gives the host Mac a
// virtual microphone fed by the RemoteMac app.
//
// It publishes two devices that share one ring buffer and one clock:
//
//   "RemoteMac Microphone"  input-only, visible. Apps (Zoom, browsers, FaceTime…) record from it.
//   "RemoteMac Mic Feed"    output-only, hidden. The RemoteMac app plays the viewer's microphone into it.
//
// Whatever is written to the feed at sample time T is what the microphone delivers at sample
// time T. Both devices derive their timeline from the same host-clock anchor, so they never drift
// against each other. Keeping them separate means the microphone never shows up as a speaker,
// and "is anything recording from the microphone?" is simply the microphone device's standard
// DeviceIsRunningSomewhere property, which the app watches to switch the real mic on and off.

#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>

#pragma mark Configuration

enum {
    kObjectID_PlugIn = kAudioObjectPlugInObject,
    kObjectID_MicDevice = 2,
    kObjectID_MicStream = 3,
    kObjectID_FeedDevice = 4,
    kObjectID_FeedStream = 5,
};

#define kSampleRate 48000.0
#define kChannels 2
#define kBytesPerFrame (kChannels * sizeof(Float32))
#define kRingFrames 65536 // power of two, ~1.4 s
#define kZeroTimeStampPeriod 16384

#define kPlugIn_BundleID "com.remotemac.app.audiodriver"
#define kManufacturer "RemoteMac"
#define kMicDevice_Name "RemoteMac Microphone"
#define kMicDevice_UID "RemoteMacMicrophone_UID"
#define kMicDevice_ModelUID "RemoteMacMicrophone_ModelUID"
#define kFeedDevice_Name "RemoteMac Mic Feed"
#define kFeedDevice_UID "RemoteMacMicFeed_UID"
#define kFeedDevice_ModelUID "RemoteMacMicFeed_ModelUID"

#pragma mark State

static AudioServerPlugInHostRef gHost = NULL;
static pthread_mutex_t gStateMutex = PTHREAD_MUTEX_INITIALIZER;
static UInt32 gRefCount = 0;
static UInt32 gMicIOCount = 0;
static UInt32 gFeedIOCount = 0;
static Float64 gHostTicksPerFrame = 0.0;
static UInt64 gAnchorHostTime = 0;

static Float32 gRing[kRingFrames * kChannels];
// Sample time just past the newest frame the feed has written. Frames in
// [gValidEnd - kRingFrames, gValidEnd) hold real data or explicit silence.
static _Atomic int64_t gValidEnd = 0;

#pragma mark Helpers

static bool IsDevice(AudioObjectID id) { return id == kObjectID_MicDevice || id == kObjectID_FeedDevice; }
static bool IsStream(AudioObjectID id) { return id == kObjectID_MicStream || id == kObjectID_FeedStream; }
static bool IsMicSide(AudioObjectID id) { return id == kObjectID_MicDevice || id == kObjectID_MicStream; }
static AudioObjectID StreamOf(AudioObjectID device) { return device == kObjectID_MicDevice ? kObjectID_MicStream : kObjectID_FeedStream; }
static AudioObjectID DeviceOf(AudioObjectID stream) { return stream == kObjectID_MicStream ? kObjectID_MicDevice : kObjectID_FeedDevice; }

static AudioStreamBasicDescription StreamFormat(void) {
    AudioStreamBasicDescription f;
    memset(&f, 0, sizeof(f));
    f.mSampleRate = kSampleRate;
    f.mFormatID = kAudioFormatLinearPCM;
    f.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked;
    f.mBytesPerPacket = kBytesPerFrame;
    f.mFramesPerPacket = 1;
    f.mBytesPerFrame = kBytesPerFrame;
    f.mChannelsPerFrame = kChannels;
    f.mBitsPerChannel = 32;
    return f;
}

static bool FormatMatches(const AudioStreamBasicDescription *f) {
    return f->mFormatID == kAudioFormatLinearPCM && f->mSampleRate == kSampleRate && f->mChannelsPerFrame == kChannels &&
           f->mBitsPerChannel == 32 && f->mBytesPerFrame == kBytesPerFrame && f->mFramesPerPacket == 1 &&
           (f->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
}

// Does the stream that belongs to `device` exist in `scope`?
static bool DeviceHasStreamInScope(AudioObjectID device, AudioObjectPropertyScope scope) {
    if (scope == kAudioObjectPropertyScopeGlobal) return true;
    if (device == kObjectID_MicDevice) return scope == kAudioObjectPropertyScopeInput;
    return scope == kAudioObjectPropertyScopeOutput;
}

#pragma mark Prototypes

static HRESULT RM_QueryInterface(void *inDriver, REFIID inUUID, LPVOID *outInterface);
static ULONG RM_AddRef(void *inDriver);
static ULONG RM_Release(void *inDriver);
static OSStatus RM_Initialize(AudioServerPlugInDriverRef inDriver, AudioServerPlugInHostRef inHost);
static OSStatus RM_CreateDevice(AudioServerPlugInDriverRef inDriver, CFDictionaryRef inDescription, const AudioServerPlugInClientInfo *inClientInfo, AudioObjectID *outDeviceObjectID);
static OSStatus RM_DestroyDevice(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID);
static OSStatus RM_AddDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, const AudioServerPlugInClientInfo *inClientInfo);
static OSStatus RM_RemoveDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, const AudioServerPlugInClientInfo *inClientInfo);
static OSStatus RM_PerformDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt64 inChangeAction, void *inChangeInfo);
static OSStatus RM_AbortDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt64 inChangeAction, void *inChangeInfo);
static Boolean RM_HasProperty(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress);
static OSStatus RM_IsPropertySettable(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, Boolean *outIsSettable);
static OSStatus RM_GetPropertyDataSize(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 *outDataSize);
static OSStatus RM_GetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 inDataSize, UInt32 *outDataSize, void *outData);
static OSStatus RM_SetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 inDataSize, const void *inData);
static OSStatus RM_StartIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID);
static OSStatus RM_StopIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID);
static OSStatus RM_GetZeroTimeStamp(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, Float64 *outSampleTime, UInt64 *outHostTime, UInt64 *outSeed);
static OSStatus RM_WillDoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, UInt32 inOperationID, Boolean *outWillDo, Boolean *outWillDoInPlace);
static OSStatus RM_BeginIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo);
static OSStatus RM_DoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, AudioObjectID inStreamObjectID, UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo, void *ioMainBuffer, void *ioSecondaryBuffer);
static OSStatus RM_EndIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo);

static AudioServerPlugInDriverInterface gDriverInterface = {
    NULL,
    RM_QueryInterface,
    RM_AddRef,
    RM_Release,
    RM_Initialize,
    RM_CreateDevice,
    RM_DestroyDevice,
    RM_AddDeviceClient,
    RM_RemoveDeviceClient,
    RM_PerformDeviceConfigurationChange,
    RM_AbortDeviceConfigurationChange,
    RM_HasProperty,
    RM_IsPropertySettable,
    RM_GetPropertyDataSize,
    RM_GetPropertyData,
    RM_SetPropertyData,
    RM_StartIO,
    RM_StopIO,
    RM_GetZeroTimeStamp,
    RM_WillDoIOOperation,
    RM_BeginIOOperation,
    RM_DoIOOperation,
    RM_EndIOOperation,
};
static AudioServerPlugInDriverInterface *gDriverInterfacePtr = &gDriverInterface;
static AudioServerPlugInDriverRef gDriverRef = &gDriverInterfacePtr;

#pragma mark Factory

// Named in Info.plist under CFPlugInFactories.
void *RemoteMacAudio_Create(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID);
void *RemoteMacAudio_Create(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID) {
    (void)inAllocator;
    if (CFEqual(inRequestedTypeUUID, kAudioServerPlugInTypeUUID)) return gDriverRef;
    return NULL;
}

#pragma mark Inheritance

static HRESULT RM_QueryInterface(void *inDriver, REFIID inUUID, LPVOID *outInterface) {
    if (inDriver != gDriverRef) return kAudioHardwareBadObjectError;
    if (outInterface == NULL) return kAudioHardwareIllegalOperationError;
    CFUUIDRef requested = CFUUIDCreateFromUUIDBytes(NULL, inUUID);
    if (requested == NULL) return kAudioHardwareIllegalOperationError;
    HRESULT result = E_NOINTERFACE;
    if (CFEqual(requested, IUnknownUUID) || CFEqual(requested, kAudioServerPlugInDriverInterfaceUUID)) {
        pthread_mutex_lock(&gStateMutex);
        ++gRefCount;
        pthread_mutex_unlock(&gStateMutex);
        *outInterface = gDriverRef;
        result = 0;
    }
    CFRelease(requested);
    return result;
}

static ULONG RM_AddRef(void *inDriver) {
    if (inDriver != gDriverRef) return 0;
    pthread_mutex_lock(&gStateMutex);
    if (gRefCount < UINT32_MAX) ++gRefCount;
    ULONG result = gRefCount;
    pthread_mutex_unlock(&gStateMutex);
    return result;
}

static ULONG RM_Release(void *inDriver) {
    if (inDriver != gDriverRef) return 0;
    pthread_mutex_lock(&gStateMutex);
    if (gRefCount > 0) --gRefCount;
    ULONG result = gRefCount;
    pthread_mutex_unlock(&gStateMutex);
    return result;
}

#pragma mark Basic operations

static OSStatus RM_Initialize(AudioServerPlugInDriverRef inDriver, AudioServerPlugInHostRef inHost) {
    if (inDriver != gDriverRef) return kAudioHardwareBadObjectError;
    gHost = inHost;
    struct mach_timebase_info timebase;
    mach_timebase_info(&timebase);
    Float64 hostTicksPerSecond = ((Float64)timebase.denom / (Float64)timebase.numer) * 1000000000.0;
    gHostTicksPerFrame = hostTicksPerSecond / kSampleRate;
    gAnchorHostTime = mach_absolute_time();
    memset(gRing, 0, sizeof(gRing));
    atomic_store(&gValidEnd, 0);
    return kAudioHardwareNoError;
}

static OSStatus RM_CreateDevice(AudioServerPlugInDriverRef inDriver, CFDictionaryRef inDescription, const AudioServerPlugInClientInfo *inClientInfo, AudioObjectID *outDeviceObjectID) {
    (void)inDriver; (void)inDescription; (void)inClientInfo; (void)outDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus RM_DestroyDevice(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID) {
    (void)inDriver; (void)inDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus RM_AddDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, const AudioServerPlugInClientInfo *inClientInfo) {
    (void)inClientInfo;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    return kAudioHardwareNoError;
}

static OSStatus RM_RemoveDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, const AudioServerPlugInClientInfo *inClientInfo) {
    (void)inClientInfo;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    return kAudioHardwareNoError;
}

static OSStatus RM_PerformDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt64 inChangeAction, void *inChangeInfo) {
    (void)inChangeAction; (void)inChangeInfo;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    return kAudioHardwareNoError;
}

static OSStatus RM_AbortDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt64 inChangeAction, void *inChangeInfo) {
    (void)inChangeAction; (void)inChangeInfo;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    return kAudioHardwareNoError;
}

#pragma mark Properties

static Boolean RM_HasProperty(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress) {
    (void)inClientProcessID;
    if (inDriver != gDriverRef || inAddress == NULL) return false;
    if (inObjectID == kObjectID_PlugIn) {
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
            case kAudioObjectPropertyOwner:
            case kAudioObjectPropertyManufacturer:
            case kAudioObjectPropertyOwnedObjects:
            case kAudioPlugInPropertyBoxList:
            case kAudioPlugInPropertyTranslateUIDToBox:
            case kAudioPlugInPropertyDeviceList:
            case kAudioPlugInPropertyTranslateUIDToDevice:
            case kAudioPlugInPropertyResourceBundle:
                return true;
        }
        return false;
    }
    if (IsDevice(inObjectID)) {
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
            case kAudioObjectPropertyOwner:
            case kAudioObjectPropertyName:
            case kAudioObjectPropertyManufacturer:
            case kAudioObjectPropertyOwnedObjects:
            case kAudioDevicePropertyDeviceUID:
            case kAudioDevicePropertyModelUID:
            case kAudioDevicePropertyTransportType:
            case kAudioDevicePropertyRelatedDevices:
            case kAudioDevicePropertyClockDomain:
            case kAudioDevicePropertyDeviceIsAlive:
            case kAudioDevicePropertyDeviceIsRunning:
            case kAudioObjectPropertyControlList:
            case kAudioDevicePropertyNominalSampleRate:
            case kAudioDevicePropertyAvailableNominalSampleRates:
            case kAudioDevicePropertyIsHidden:
            case kAudioDevicePropertyZeroTimeStampPeriod:
            case kAudioDevicePropertyStreams:
                return true;
            case kAudioDevicePropertyDeviceCanBeDefaultDevice:
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyLatency:
            case kAudioDevicePropertySafetyOffset:
            case kAudioDevicePropertyPreferredChannelsForStereo:
            case kAudioDevicePropertyPreferredChannelLayout:
                return inAddress->mScope == kAudioObjectPropertyScopeInput || inAddress->mScope == kAudioObjectPropertyScopeOutput;
        }
        return false;
    }
    if (IsStream(inObjectID)) {
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
            case kAudioObjectPropertyOwner:
            case kAudioObjectPropertyOwnedObjects:
            case kAudioStreamPropertyIsActive:
            case kAudioStreamPropertyDirection:
            case kAudioStreamPropertyTerminalType:
            case kAudioStreamPropertyStartingChannel:
            case kAudioStreamPropertyLatency:
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat:
            case kAudioStreamPropertyAvailableVirtualFormats:
            case kAudioStreamPropertyAvailablePhysicalFormats:
                return true;
        }
        return false;
    }
    return false;
}

static OSStatus RM_IsPropertySettable(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, Boolean *outIsSettable) {
    if (inDriver != gDriverRef) return kAudioHardwareBadObjectError;
    if (inAddress == NULL || outIsSettable == NULL) return kAudioHardwareIllegalOperationError;
    if (!RM_HasProperty(inDriver, inObjectID, inClientProcessID, inAddress)) return kAudioHardwareUnknownPropertyError;
    *outIsSettable = false;
    if (IsStream(inObjectID)) {
        switch (inAddress->mSelector) {
            case kAudioStreamPropertyIsActive:
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat:
                *outIsSettable = true;
                break;
        }
    } else if (IsDevice(inObjectID) && inAddress->mSelector == kAudioDevicePropertyNominalSampleRate) {
        *outIsSettable = true; // accepted only if it is the one rate we support
    }
    return kAudioHardwareNoError;
}

static OSStatus RM_GetPropertyDataSize(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 *outDataSize) {
    (void)inQualifierDataSize; (void)inQualifierData;
    if (inDriver != gDriverRef) return kAudioHardwareBadObjectError;
    if (inAddress == NULL || outDataSize == NULL) return kAudioHardwareIllegalOperationError;
    if (!RM_HasProperty(inDriver, inObjectID, inClientProcessID, inAddress)) return kAudioHardwareUnknownPropertyError;

    if (inObjectID == kObjectID_PlugIn) {
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass: *outDataSize = sizeof(AudioClassID); break;
            case kAudioObjectPropertyOwner: *outDataSize = sizeof(AudioObjectID); break;
            case kAudioObjectPropertyManufacturer:
            case kAudioPlugInPropertyResourceBundle: *outDataSize = sizeof(CFStringRef); break;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioPlugInPropertyDeviceList: *outDataSize = 2 * sizeof(AudioObjectID); break;
            case kAudioPlugInPropertyBoxList: *outDataSize = 0; break;
            case kAudioPlugInPropertyTranslateUIDToBox:
            case kAudioPlugInPropertyTranslateUIDToDevice: *outDataSize = sizeof(AudioObjectID); break;
        }
        return kAudioHardwareNoError;
    }
    if (IsDevice(inObjectID)) {
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass: *outDataSize = sizeof(AudioClassID); break;
            case kAudioObjectPropertyOwner: *outDataSize = sizeof(AudioObjectID); break;
            case kAudioObjectPropertyName:
            case kAudioObjectPropertyManufacturer:
            case kAudioDevicePropertyDeviceUID:
            case kAudioDevicePropertyModelUID: *outDataSize = sizeof(CFStringRef); break;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioDevicePropertyStreams:
                *outDataSize = DeviceHasStreamInScope(inObjectID, inAddress->mScope) ? sizeof(AudioObjectID) : 0;
                break;
            case kAudioObjectPropertyControlList: *outDataSize = 0; break;
            case kAudioDevicePropertyRelatedDevices: *outDataSize = sizeof(AudioObjectID); break;
            case kAudioDevicePropertyTransportType:
            case kAudioDevicePropertyClockDomain:
            case kAudioDevicePropertyDeviceIsAlive:
            case kAudioDevicePropertyDeviceIsRunning:
            case kAudioDevicePropertyDeviceCanBeDefaultDevice:
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyLatency:
            case kAudioDevicePropertySafetyOffset:
            case kAudioDevicePropertyIsHidden:
            case kAudioDevicePropertyZeroTimeStampPeriod: *outDataSize = sizeof(UInt32); break;
            case kAudioDevicePropertyNominalSampleRate: *outDataSize = sizeof(Float64); break;
            case kAudioDevicePropertyAvailableNominalSampleRates: *outDataSize = sizeof(AudioValueRange); break;
            case kAudioDevicePropertyPreferredChannelsForStereo: *outDataSize = 2 * sizeof(UInt32); break;
            case kAudioDevicePropertyPreferredChannelLayout:
                *outDataSize = (UInt32)(offsetof(AudioChannelLayout, mChannelDescriptions) + kChannels * sizeof(AudioChannelDescription));
                break;
        }
        return kAudioHardwareNoError;
    }
    switch (inAddress->mSelector) { // stream
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass: *outDataSize = sizeof(AudioClassID); break;
        case kAudioObjectPropertyOwner: *outDataSize = sizeof(AudioObjectID); break;
        case kAudioObjectPropertyOwnedObjects: *outDataSize = 0; break;
        case kAudioStreamPropertyIsActive:
        case kAudioStreamPropertyDirection:
        case kAudioStreamPropertyTerminalType:
        case kAudioStreamPropertyStartingChannel:
        case kAudioStreamPropertyLatency: *outDataSize = sizeof(UInt32); break;
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat: *outDataSize = sizeof(AudioStreamBasicDescription); break;
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats: *outDataSize = sizeof(AudioStreamRangedDescription); break;
    }
    return kAudioHardwareNoError;
}

#define REQUIRE_SIZE(type) \
    do { if (inDataSize < sizeof(type)) return kAudioHardwareBadPropertySizeError; } while (0)

static OSStatus RM_GetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 inDataSize, UInt32 *outDataSize, void *outData) {
    if (inDriver != gDriverRef) return kAudioHardwareBadObjectError;
    if (inAddress == NULL || outDataSize == NULL || outData == NULL) return kAudioHardwareIllegalOperationError;
    if (!RM_HasProperty(inDriver, inObjectID, inClientProcessID, inAddress)) return kAudioHardwareUnknownPropertyError;

    if (inObjectID == kObjectID_PlugIn) {
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
                REQUIRE_SIZE(AudioClassID);
                *((AudioClassID *)outData) = kAudioObjectClassID;
                *outDataSize = sizeof(AudioClassID);
                break;
            case kAudioObjectPropertyClass:
                REQUIRE_SIZE(AudioClassID);
                *((AudioClassID *)outData) = kAudioPlugInClassID;
                *outDataSize = sizeof(AudioClassID);
                break;
            case kAudioObjectPropertyOwner:
                REQUIRE_SIZE(AudioObjectID);
                *((AudioObjectID *)outData) = kAudioObjectUnknown;
                *outDataSize = sizeof(AudioObjectID);
                break;
            case kAudioObjectPropertyManufacturer:
                REQUIRE_SIZE(CFStringRef);
                *((CFStringRef *)outData) = CFSTR(kManufacturer);
                *outDataSize = sizeof(CFStringRef);
                break;
            case kAudioPlugInPropertyResourceBundle:
                REQUIRE_SIZE(CFStringRef);
                *((CFStringRef *)outData) = CFSTR("");
                *outDataSize = sizeof(CFStringRef);
                break;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioPlugInPropertyDeviceList: {
                UInt32 count = inDataSize / sizeof(AudioObjectID);
                if (count > 2) count = 2;
                if (count > 0) ((AudioObjectID *)outData)[0] = kObjectID_MicDevice;
                if (count > 1) ((AudioObjectID *)outData)[1] = kObjectID_FeedDevice;
                *outDataSize = count * sizeof(AudioObjectID);
                break;
            }
            case kAudioPlugInPropertyBoxList:
                *outDataSize = 0;
                break;
            case kAudioPlugInPropertyTranslateUIDToBox:
                REQUIRE_SIZE(AudioObjectID);
                *((AudioObjectID *)outData) = kAudioObjectUnknown;
                *outDataSize = sizeof(AudioObjectID);
                break;
            case kAudioPlugInPropertyTranslateUIDToDevice: {
                REQUIRE_SIZE(AudioObjectID);
                if (inQualifierDataSize != sizeof(CFStringRef) || inQualifierData == NULL) return kAudioHardwareBadPropertySizeError;
                CFStringRef uid = *((CFStringRef *)inQualifierData);
                AudioObjectID found = kAudioObjectUnknown;
                if (uid != NULL) {
                    if (CFStringCompare(uid, CFSTR(kMicDevice_UID), 0) == kCFCompareEqualTo) found = kObjectID_MicDevice;
                    else if (CFStringCompare(uid, CFSTR(kFeedDevice_UID), 0) == kCFCompareEqualTo) found = kObjectID_FeedDevice;
                }
                *((AudioObjectID *)outData) = found;
                *outDataSize = sizeof(AudioObjectID);
                break;
            }
        }
        return kAudioHardwareNoError;
    }

    if (IsDevice(inObjectID)) {
        const bool mic = inObjectID == kObjectID_MicDevice;
        switch (inAddress->mSelector) {
            case kAudioObjectPropertyBaseClass:
                REQUIRE_SIZE(AudioClassID);
                *((AudioClassID *)outData) = kAudioObjectClassID;
                *outDataSize = sizeof(AudioClassID);
                break;
            case kAudioObjectPropertyClass:
                REQUIRE_SIZE(AudioClassID);
                *((AudioClassID *)outData) = kAudioDeviceClassID;
                *outDataSize = sizeof(AudioClassID);
                break;
            case kAudioObjectPropertyOwner:
                REQUIRE_SIZE(AudioObjectID);
                *((AudioObjectID *)outData) = kObjectID_PlugIn;
                *outDataSize = sizeof(AudioObjectID);
                break;
            case kAudioObjectPropertyName:
                REQUIRE_SIZE(CFStringRef);
                *((CFStringRef *)outData) = mic ? CFSTR(kMicDevice_Name) : CFSTR(kFeedDevice_Name);
                *outDataSize = sizeof(CFStringRef);
                break;
            case kAudioObjectPropertyManufacturer:
                REQUIRE_SIZE(CFStringRef);
                *((CFStringRef *)outData) = CFSTR(kManufacturer);
                *outDataSize = sizeof(CFStringRef);
                break;
            case kAudioDevicePropertyDeviceUID:
                REQUIRE_SIZE(CFStringRef);
                *((CFStringRef *)outData) = mic ? CFSTR(kMicDevice_UID) : CFSTR(kFeedDevice_UID);
                *outDataSize = sizeof(CFStringRef);
                break;
            case kAudioDevicePropertyModelUID:
                REQUIRE_SIZE(CFStringRef);
                *((CFStringRef *)outData) = mic ? CFSTR(kMicDevice_ModelUID) : CFSTR(kFeedDevice_ModelUID);
                *outDataSize = sizeof(CFStringRef);
                break;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioDevicePropertyStreams:
                if (DeviceHasStreamInScope(inObjectID, inAddress->mScope) && inDataSize >= sizeof(AudioObjectID)) {
                    *((AudioObjectID *)outData) = StreamOf(inObjectID);
                    *outDataSize = sizeof(AudioObjectID);
                } else {
                    *outDataSize = 0;
                }
                break;
            case kAudioObjectPropertyControlList:
                *outDataSize = 0;
                break;
            case kAudioDevicePropertyRelatedDevices:
                REQUIRE_SIZE(AudioObjectID);
                *((AudioObjectID *)outData) = inObjectID;
                *outDataSize = sizeof(AudioObjectID);
                break;
            case kAudioDevicePropertyTransportType:
                REQUIRE_SIZE(UInt32);
                *((UInt32 *)outData) = kAudioDeviceTransportTypeVirtual;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyClockDomain:
                REQUIRE_SIZE(UInt32);
                // Both devices run off the same clock; a shared non-zero domain tells the HAL so.
                *((UInt32 *)outData) = 0x524D4143; // 'RMAC'
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyDeviceIsAlive:
                REQUIRE_SIZE(UInt32);
                *((UInt32 *)outData) = 1;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyDeviceIsRunning:
                REQUIRE_SIZE(UInt32);
                pthread_mutex_lock(&gStateMutex);
                *((UInt32 *)outData) = (mic ? gMicIOCount : gFeedIOCount) > 0 ? 1 : 0;
                pthread_mutex_unlock(&gStateMutex);
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyDeviceCanBeDefaultDevice:
                REQUIRE_SIZE(UInt32);
                // The microphone may be chosen as the default input. The feed is plumbing: never a default.
                *((UInt32 *)outData) = (mic && inAddress->mScope == kAudioObjectPropertyScopeInput) ? 1 : 0;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
                REQUIRE_SIZE(UInt32);
                *((UInt32 *)outData) = 0;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyLatency:
            case kAudioDevicePropertySafetyOffset:
                REQUIRE_SIZE(UInt32);
                *((UInt32 *)outData) = 0;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyIsHidden:
                REQUIRE_SIZE(UInt32);
                *((UInt32 *)outData) = mic ? 0 : 1;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyZeroTimeStampPeriod:
                REQUIRE_SIZE(UInt32);
                *((UInt32 *)outData) = kZeroTimeStampPeriod;
                *outDataSize = sizeof(UInt32);
                break;
            case kAudioDevicePropertyNominalSampleRate:
                REQUIRE_SIZE(Float64);
                *((Float64 *)outData) = kSampleRate;
                *outDataSize = sizeof(Float64);
                break;
            case kAudioDevicePropertyAvailableNominalSampleRates:
                if (inDataSize >= sizeof(AudioValueRange)) {
                    ((AudioValueRange *)outData)->mMinimum = kSampleRate;
                    ((AudioValueRange *)outData)->mMaximum = kSampleRate;
                    *outDataSize = sizeof(AudioValueRange);
                } else {
                    *outDataSize = 0;
                }
                break;
            case kAudioDevicePropertyPreferredChannelsForStereo:
                if (inDataSize < 2 * sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                ((UInt32 *)outData)[0] = 1;
                ((UInt32 *)outData)[1] = 2;
                *outDataSize = 2 * sizeof(UInt32);
                break;
            case kAudioDevicePropertyPreferredChannelLayout: {
                UInt32 size = (UInt32)(offsetof(AudioChannelLayout, mChannelDescriptions) + kChannels * sizeof(AudioChannelDescription));
                if (inDataSize < size) return kAudioHardwareBadPropertySizeError;
                AudioChannelLayout *layout = (AudioChannelLayout *)outData;
                memset(layout, 0, size);
                layout->mChannelLayoutTag = kAudioChannelLayoutTag_UseChannelDescriptions;
                layout->mNumberChannelDescriptions = kChannels;
                layout->mChannelDescriptions[0].mChannelLabel = kAudioChannelLabel_Left;
                layout->mChannelDescriptions[1].mChannelLabel = kAudioChannelLabel_Right;
                *outDataSize = size;
                break;
            }
        }
        return kAudioHardwareNoError;
    }

    // Streams.
    const bool input = inObjectID == kObjectID_MicStream;
    switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
            REQUIRE_SIZE(AudioClassID);
            *((AudioClassID *)outData) = kAudioObjectClassID;
            *outDataSize = sizeof(AudioClassID);
            break;
        case kAudioObjectPropertyClass:
            REQUIRE_SIZE(AudioClassID);
            *((AudioClassID *)outData) = kAudioStreamClassID;
            *outDataSize = sizeof(AudioClassID);
            break;
        case kAudioObjectPropertyOwner:
            REQUIRE_SIZE(AudioObjectID);
            *((AudioObjectID *)outData) = DeviceOf(inObjectID);
            *outDataSize = sizeof(AudioObjectID);
            break;
        case kAudioObjectPropertyOwnedObjects:
            *outDataSize = 0;
            break;
        case kAudioStreamPropertyIsActive:
            REQUIRE_SIZE(UInt32);
            *((UInt32 *)outData) = 1;
            *outDataSize = sizeof(UInt32);
            break;
        case kAudioStreamPropertyDirection:
            REQUIRE_SIZE(UInt32);
            *((UInt32 *)outData) = input ? 1 : 0;
            *outDataSize = sizeof(UInt32);
            break;
        case kAudioStreamPropertyTerminalType:
            REQUIRE_SIZE(UInt32);
            *((UInt32 *)outData) = input ? kAudioStreamTerminalTypeMicrophone : kAudioStreamTerminalTypeLine;
            *outDataSize = sizeof(UInt32);
            break;
        case kAudioStreamPropertyStartingChannel:
            REQUIRE_SIZE(UInt32);
            *((UInt32 *)outData) = 1;
            *outDataSize = sizeof(UInt32);
            break;
        case kAudioStreamPropertyLatency:
            REQUIRE_SIZE(UInt32);
            *((UInt32 *)outData) = 0;
            *outDataSize = sizeof(UInt32);
            break;
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat:
            REQUIRE_SIZE(AudioStreamBasicDescription);
            *((AudioStreamBasicDescription *)outData) = StreamFormat();
            *outDataSize = sizeof(AudioStreamBasicDescription);
            break;
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats:
            if (inDataSize >= sizeof(AudioStreamRangedDescription)) {
                AudioStreamRangedDescription *d = (AudioStreamRangedDescription *)outData;
                d->mFormat = StreamFormat();
                d->mSampleRateRange.mMinimum = kSampleRate;
                d->mSampleRateRange.mMaximum = kSampleRate;
                *outDataSize = sizeof(AudioStreamRangedDescription);
            } else {
                *outDataSize = 0;
            }
            break;
    }
    return kAudioHardwareNoError;
}

static OSStatus RM_SetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID, pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress, UInt32 inQualifierDataSize, const void *inQualifierData, UInt32 inDataSize, const void *inData) {
    (void)inQualifierDataSize; (void)inQualifierData;
    if (inDriver != gDriverRef) return kAudioHardwareBadObjectError;
    if (inAddress == NULL || inData == NULL) return kAudioHardwareIllegalOperationError;
    if (!RM_HasProperty(inDriver, inObjectID, inClientProcessID, inAddress)) return kAudioHardwareUnknownPropertyError;

    if (IsDevice(inObjectID) && inAddress->mSelector == kAudioDevicePropertyNominalSampleRate) {
        if (inDataSize != sizeof(Float64)) return kAudioHardwareBadPropertySizeError;
        return *((const Float64 *)inData) == kSampleRate ? kAudioHardwareNoError : kAudioHardwareIllegalOperationError;
    }
    if (IsStream(inObjectID)) {
        switch (inAddress->mSelector) {
            case kAudioStreamPropertyIsActive:
                if (inDataSize != sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                return kAudioHardwareNoError; // always active; accept and ignore
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat:
                if (inDataSize != sizeof(AudioStreamBasicDescription)) return kAudioHardwareBadPropertySizeError;
                return FormatMatches((const AudioStreamBasicDescription *)inData) ? kAudioHardwareNoError : kAudioDeviceUnsupportedFormatError;
        }
    }
    return kAudioHardwareUnsupportedOperationError;
}

#pragma mark IO

static OSStatus RM_StartIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID) {
    (void)inClientID;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    pthread_mutex_lock(&gStateMutex);
    UInt32 *count = IsMicSide(inDeviceObjectID) ? &gMicIOCount : &gFeedIOCount;
    OSStatus result = kAudioHardwareNoError;
    if (*count == UINT32_MAX) result = kAudioHardwareIllegalOperationError;
    else ++(*count);
    pthread_mutex_unlock(&gStateMutex);
    return result;
}

static OSStatus RM_StopIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID) {
    (void)inClientID;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    pthread_mutex_lock(&gStateMutex);
    UInt32 *count = IsMicSide(inDeviceObjectID) ? &gMicIOCount : &gFeedIOCount;
    OSStatus result = kAudioHardwareNoError;
    if (*count == 0) result = kAudioHardwareIllegalOperationError;
    else --(*count);
    pthread_mutex_unlock(&gStateMutex);
    return result;
}

static OSStatus RM_GetZeroTimeStamp(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, Float64 *outSampleTime, UInt64 *outHostTime, UInt64 *outSeed) {
    (void)inClientID;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    // Both devices count periods from the same anchor, so sample time T means the same instant on each.
    const Float64 ticksPerPeriod = gHostTicksPerFrame * (Float64)kZeroTimeStampPeriod;
    const UInt64 now = mach_absolute_time();
    const UInt64 periods = (UInt64)((Float64)(now - gAnchorHostTime) / ticksPerPeriod);
    *outSampleTime = (Float64)periods * (Float64)kZeroTimeStampPeriod;
    *outHostTime = gAnchorHostTime + (UInt64)((Float64)periods * ticksPerPeriod);
    *outSeed = 1;
    return kAudioHardwareNoError;
}

static OSStatus RM_WillDoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, UInt32 inOperationID, Boolean *outWillDo, Boolean *outWillDoInPlace) {
    (void)inClientID;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    bool willDo = false;
    if (inDeviceObjectID == kObjectID_MicDevice) willDo = inOperationID == kAudioServerPlugInIOOperationReadInput;
    else willDo = inOperationID == kAudioServerPlugInIOOperationWriteMix;
    if (outWillDo != NULL) *outWillDo = willDo;
    if (outWillDoInPlace != NULL) *outWillDoInPlace = true;
    return kAudioHardwareNoError;
}

static OSStatus RM_BeginIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo) {
    (void)inClientID; (void)inOperationID; (void)inIOBufferFrameSize; (void)inIOCycleInfo;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    return kAudioHardwareNoError;
}

// Real-time: no locks, no allocation.
static OSStatus RM_DoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, AudioObjectID inStreamObjectID, UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo, void *ioMainBuffer, void *ioSecondaryBuffer) {
    (void)inClientID; (void)ioSecondaryBuffer;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    if (inStreamObjectID != StreamOf(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    if (ioMainBuffer == NULL || inIOCycleInfo == NULL) return kAudioHardwareNoError;
    Float32 *buffer = (Float32 *)ioMainBuffer;
    const int64_t frames = (int64_t)inIOBufferFrameSize;

    if (inOperationID == kAudioServerPlugInIOOperationWriteMix && inDeviceObjectID == kObjectID_FeedDevice) {
        const int64_t start = (int64_t)inIOCycleInfo->mOutputTime.mSampleTime;
        if (start < 0) return kAudioHardwareNoError;
        const int64_t validEnd = atomic_load_explicit(&gValidEnd, memory_order_relaxed);
        // The feed just (re)started or skipped ahead: make the gap explicit silence so the
        // microphone never replays whatever the ring held one lap ago.
        if (start > validEnd) {
            int64_t gap = start - validEnd;
            if (gap >= kRingFrames) {
                memset(gRing, 0, sizeof(gRing));
            } else {
                for (int64_t i = 0; i < gap; ++i) {
                    Float32 *slot = &gRing[((validEnd + i) & (kRingFrames - 1)) * kChannels];
                    slot[0] = 0.0f;
                    slot[1] = 0.0f;
                }
            }
        }
        for (int64_t i = 0; i < frames; ++i) {
            Float32 *slot = &gRing[((start + i) & (kRingFrames - 1)) * kChannels];
            slot[0] = buffer[i * kChannels];
            slot[1] = buffer[i * kChannels + 1];
        }
        atomic_store_explicit(&gValidEnd, start + frames, memory_order_release);
    } else if (inOperationID == kAudioServerPlugInIOOperationReadInput && inDeviceObjectID == kObjectID_MicDevice) {
        const int64_t start = (int64_t)inIOCycleInfo->mInputTime.mSampleTime;
        const int64_t validEnd = atomic_load_explicit(&gValidEnd, memory_order_acquire);
        const int64_t validStart = validEnd - kRingFrames;
        for (int64_t i = 0; i < frames; ++i) {
            const int64_t t = start + i;
            if (t >= validStart && t < validEnd && t >= 0) {
                const Float32 *slot = &gRing[(t & (kRingFrames - 1)) * kChannels];
                buffer[i * kChannels] = slot[0];
                buffer[i * kChannels + 1] = slot[1];
            } else {
                buffer[i * kChannels] = 0.0f;
                buffer[i * kChannels + 1] = 0.0f;
            }
        }
    }
    return kAudioHardwareNoError;
}

static OSStatus RM_EndIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo) {
    (void)inClientID; (void)inOperationID; (void)inIOBufferFrameSize; (void)inIOCycleInfo;
    if (inDriver != gDriverRef || !IsDevice(inDeviceObjectID)) return kAudioHardwareBadObjectError;
    return kAudioHardwareNoError;
}
