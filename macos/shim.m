#import "shim.h"

#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>
#import <ServiceManagement/ServiceManagement.h>
#import <WebKit/WebKit.h>

#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// -----------------------------------------------------------------------------
// Global Audio Session State (owned by ConnectionSupervisor thread)
// -----------------------------------------------------------------------------

static AudioObjectID gTapID = kAudioObjectUnknown;
static AudioObjectID gAggDeviceID = kAudioObjectUnknown;
static AudioObjectID gTargetDeviceID = kAudioObjectUnknown;
static AudioDeviceIOProcID gIOProcID = NULL;
static AudioComponentInstance gOutputUnit = NULL;
static double gOutputSampleRate = 48000.0;
static _Atomic double gTapSampleRate = 48000.0;
static void *gDspCtx = NULL;
static BOOL gGlobalListenersRegistered = NO;
static BOOL gSessionListenersRegistered = NO;

#define ENOIA_MAX_SCRATCH_FRAMES 8192

// Start and stop run on the supervisor thread, the last stop on the main thread while the app quits. Whoever holds
// this semaphore owns the session state above.
static _Atomic bool gQuitting = false;
static dispatch_semaphore_t session_lock(void) {
    static dispatch_semaphore_t s;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ s = dispatch_semaphore_create(1); });
    return s;
}

// -----------------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------------

void enoia_free_cstr(char *ptr) {
    if (ptr != NULL) {
        free(ptr);
    }
}

static char *copy_nsstring_utf8(NSString *str) {
    if (str == nil) {
        return strdup("");
    }
    const char *utf8 = [str UTF8String];
    return strdup(utf8 ? utf8 : "");
}

static NSString *get_device_uid_string(AudioObjectID devID) {
    if (devID == kAudioObjectUnknown) return nil;
    CFStringRef uidRef = NULL;
    UInt32 size = sizeof(uidRef);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyDeviceUID,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &uidRef) != noErr || uidRef == NULL) {
        return nil;
    }
    return (__bridge_transfer NSString *)uidRef;
}

static NSString *get_device_name_string(AudioObjectID devID) {
    if (devID == kAudioObjectUnknown) return @"Unknown";
    CFStringRef nameRef = NULL;
    UInt32 size = sizeof(nameRef);
    AudioObjectPropertyAddress addr = {
        kAudioObjectPropertyName,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &nameRef) != noErr || nameRef == NULL) {
        return @"Audio Device";
    }
    return (__bridge_transfer NSString *)nameRef;
}

static AudioObjectID find_device_id_by_uid(NSString *uid) {
    if (uid == nil || uid.length == 0) return kAudioObjectUnknown;
    AudioObjectID devID = kAudioObjectUnknown;
    UInt32 size = sizeof(devID);
    CFStringRef cfUid = (__bridge CFStringRef)uid;
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, sizeof(cfUid), &cfUid, &size, &devID) != noErr) {
        return kAudioObjectUnknown;
    }
    return devID;
}

// Devices that must never be listed or chosen: our own private aggregate, and every virtual device (the output of
// another equaliser or audio router would feed back into the tap).
static BOOL is_excluded_virtual_device(AudioObjectID devID, NSString *uid) {
    if (uid != nil && [uid hasPrefix:@"local.enoia.eq"]) {
        return YES;
    }
    UInt32 transport = 0;
    UInt32 size = sizeof(transport);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyTransportType,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &transport) == noErr &&
        transport == kAudioDeviceTransportTypeVirtual) {
        return YES;
    }
    return NO;
}

static UInt32 get_output_channel_count(AudioObjectID devID) {
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyStreamConfiguration,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(devID, &addr, 0, NULL, &size) != noErr || size == 0) {
        return 0;
    }
    AudioBufferList *abl = (AudioBufferList *)malloc(size);
    if (!abl) return 0;
    UInt32 channels = 0;
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, abl) == noErr) {
        for (UInt32 i = 0; i < abl->mNumberBuffers; i++) {
            channels += abl->mBuffers[i].mNumberChannels;
        }
    }
    free(abl);
    return channels;
}

static NSString *transport_type_string(AudioObjectID devID) {
    UInt32 transport = 0;
    UInt32 size = sizeof(transport);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyTransportType,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &transport) != noErr) {
        return @"other";
    }
    switch (transport) {
        case kAudioDeviceTransportTypeBuiltIn: return @"builtIn";
        case kAudioDeviceTransportTypeBluetooth:
        case kAudioDeviceTransportTypeBluetoothLE: return @"bluetooth";
        case kAudioDeviceTransportTypeDisplayPort: return @"displayPort";
        case kAudioDeviceTransportTypeHDMI: return @"hdmi";
        case kAudioDeviceTransportTypeUSB: return @"usb";
        case kAudioDeviceTransportTypeAirPlay: return @"airPlay";
        default: return @"other";
    }
}

// Headphones or earphones? Decided in this order:
//  1. a stream of the output scope reports its terminal type (headphones: yes, speaker: no);
//  2. the output data source is 'hdpn' (the built-in headphone jack): yes;
//  3. the transport is Bluetooth: yes.
// Everything else (HDMI, USB speakers, AirPlay, unknown) counts as speakers.
static bool device_is_headphones(AudioObjectID devID) {
    AudioObjectPropertyAddress streamsAddr = {
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(devID, &streamsAddr, 0, NULL, &size) == noErr && size >= sizeof(AudioStreamID)) {
        AudioStreamID *streams = (AudioStreamID *)malloc(size);
        if (streams) {
            if (AudioObjectGetPropertyData(devID, &streamsAddr, 0, NULL, &size, streams) == noErr) {
                UInt32 count = size / sizeof(AudioStreamID);
                for (UInt32 i = 0; i < count; i++) {
                    UInt32 terminal = 0;
                    UInt32 tsize = sizeof(terminal);
                    AudioObjectPropertyAddress termAddr = {
                        kAudioStreamPropertyTerminalType,
                        kAudioObjectPropertyScopeGlobal,
                        kAudioObjectPropertyElementMain
                    };
                    if (AudioObjectGetPropertyData(streams[i], &termAddr, 0, NULL, &tsize, &terminal) != noErr) continue;
                    if (terminal == kAudioStreamTerminalTypeHeadphones) { free(streams); return true; }
                    if (terminal == kAudioStreamTerminalTypeSpeaker) { free(streams); return false; }
                }
            }
            free(streams);
        }
    }

    UInt32 source = 0;
    UInt32 ssize = sizeof(source);
    AudioObjectPropertyAddress srcAddr = {
        kAudioDevicePropertyDataSource,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &srcAddr, 0, NULL, &ssize, &source) == noErr && source == 'hdpn') {
        return true;
    }

    UInt32 transport = 0;
    UInt32 tsz = sizeof(transport);
    AudioObjectPropertyAddress trAddr = {
        kAudioDevicePropertyTransportType,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &trAddr, 0, NULL, &tsz, &transport) == noErr) {
        return transport == kAudioDeviceTransportTypeBluetooth || transport == kAudioDeviceTransportTypeBluetoothLE;
    }
    return false;
}

static double get_device_sample_rate(AudioObjectID devID) {
    Float64 sr = 48000.0;
    UInt32 size = sizeof(sr);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &sr) == noErr && sr > 0.0) {
        return (double)sr;
    }
    return 48000.0;
}

static BOOL get_device_is_alive(AudioObjectID devID) {
    UInt32 alive = 0;
    UInt32 size = sizeof(alive);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &alive) != noErr) {
        return NO;
    }
    return alive != 0;
}

static NSNumber *get_device_volume_ns(AudioObjectID devID) {
    Float32 vol = 0.0f;
    UInt32 size = sizeof(vol);
    AudioObjectPropertyAddress vmvc = {
        kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectHasProperty(devID, &vmvc) &&
        AudioObjectGetPropertyData(devID, &vmvc, 0, NULL, &size, &vol) == noErr) {
        return @(vol);
    }
    AudioObjectPropertyAddress scalarMain = {
        kAudioDevicePropertyVolumeScalar,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectHasProperty(devID, &scalarMain) &&
        AudioObjectGetPropertyData(devID, &scalarMain, 0, NULL, &size, &vol) == noErr) {
        return @(vol);
    }
    AudioObjectPropertyAddress ch1 = {
        kAudioDevicePropertyVolumeScalar,
        kAudioObjectPropertyScopeOutput,
        1
    };
    if (AudioObjectHasProperty(devID, &ch1) &&
        AudioObjectGetPropertyData(devID, &ch1, 0, NULL, &size, &vol) == noErr) {
        return @(vol);
    }
    return nil;
}

static BOOL device_can_mute(AudioObjectID devID) {
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyMute,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    Boolean settable = false;
    return AudioObjectHasProperty(devID, &addr) &&
        AudioObjectIsPropertySettable(devID, &addr, &settable) == noErr && settable;
}

static BOOL get_device_muted(AudioObjectID devID) {
    UInt32 muted = 0;
    UInt32 size = sizeof(muted);
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyMute,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectHasProperty(devID, &addr) &&
        AudioObjectGetPropertyData(devID, &addr, 0, NULL, &size, &muted) == noErr) {
        return muted != 0;
    }
    return NO;
}

// -----------------------------------------------------------------------------
// Public Audio Functions (Device Enumeration & Control)
// The Rust threads that call these have no autorelease pool of their own, so every function brings one.
// -----------------------------------------------------------------------------

char *enoia_audio_get_default_output_uid(void) {
    @autoreleasepool {
        AudioObjectID defID = kAudioObjectUnknown;
        UInt32 size = sizeof(defID);
        AudioObjectPropertyAddress addr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &size, &defID) != noErr) {
            return strdup("");
        }
        return copy_nsstring_utf8(get_device_uid_string(defID));
    }
}

int32_t enoia_audio_set_default_output_uid(const char *uid_utf8) {
    @autoreleasepool {
        if (!uid_utf8) return -50;
        NSString *uid = [NSString stringWithUTF8String:uid_utf8];
        AudioObjectID devID = find_device_id_by_uid(uid);
        if (devID == kAudioObjectUnknown) return -1;

        AudioObjectPropertyAddress outAddr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        OSStatus err = AudioObjectSetPropertyData(kAudioObjectSystemObject, &outAddr, 0, NULL, sizeof(devID), &devID);
        if (err == noErr) {
            AudioObjectPropertyAddress sysAddr = {
                kAudioHardwarePropertyDefaultSystemOutputDevice,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            AudioObjectSetPropertyData(kAudioObjectSystemObject, &sysAddr, 0, NULL, sizeof(devID), &devID);
        }
        return (int32_t)err;
    }
}

int32_t enoia_audio_set_device_volume(const char *uid_utf8, float volume) {
    @autoreleasepool {
        if (!uid_utf8) return -50;
        NSString *uid = [NSString stringWithUTF8String:uid_utf8];
        AudioObjectID devID = find_device_id_by_uid(uid);
        if (devID == kAudioObjectUnknown) return -1;

        Float32 clamped = fmaxf(0.0f, fminf(1.0f, volume));
        AudioObjectPropertyAddress vmvc = {
            kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
            kAudioObjectPropertyScopeOutput,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectHasProperty(devID, &vmvc)) {
            Boolean settable = false;
            if (AudioObjectIsPropertySettable(devID, &vmvc, &settable) == noErr && settable) {
                return (int32_t)AudioObjectSetPropertyData(devID, &vmvc, 0, NULL, sizeof(clamped), &clamped);
            }
        }

        AudioObjectPropertyAddress mainAddr = {
            kAudioDevicePropertyVolumeScalar,
            kAudioObjectPropertyScopeOutput,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectHasProperty(devID, &mainAddr)) {
            Boolean settable = false;
            if (AudioObjectIsPropertySettable(devID, &mainAddr, &settable) == noErr && settable) {
                return (int32_t)AudioObjectSetPropertyData(devID, &mainAddr, 0, NULL, sizeof(clamped), &clamped);
            }
        }

        OSStatus err = -1;
        for (UInt32 ch = 1; ch <= 2; ch++) {
            AudioObjectPropertyAddress chAddr = {
                kAudioDevicePropertyVolumeScalar,
                kAudioObjectPropertyScopeOutput,
                ch
            };
            if (AudioObjectHasProperty(devID, &chAddr)) {
                err = AudioObjectSetPropertyData(devID, &chAddr, 0, NULL, sizeof(clamped), &clamped);
            }
        }
        return (int32_t)err;
    }
}

int32_t enoia_audio_set_device_mute(const char *uid_utf8, bool muted) {
    @autoreleasepool {
        if (!uid_utf8) return -50;
        NSString *uid = [NSString stringWithUTF8String:uid_utf8];
        AudioObjectID devID = find_device_id_by_uid(uid);
        if (devID == kAudioObjectUnknown) return -1;

        UInt32 val = muted ? 1 : 0;
        AudioObjectPropertyAddress addr = {
            kAudioDevicePropertyMute,
            kAudioObjectPropertyScopeOutput,
            kAudioObjectPropertyElementMain
        };
        if (!AudioObjectHasProperty(devID, &addr)) return -1;
        return (int32_t)AudioObjectSetPropertyData(devID, &addr, 0, NULL, sizeof(val), &val);
    }
}

char *enoia_audio_list_devices_json(void) {
    @autoreleasepool {
        AudioObjectID defaultID = kAudioObjectUnknown;
        UInt32 defSize = sizeof(defaultID);
        AudioObjectPropertyAddress defAddr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectGetPropertyData(kAudioObjectSystemObject, &defAddr, 0, NULL, &defSize, &defaultID);

        AudioObjectPropertyAddress devListAddr = {
            kAudioHardwarePropertyDevices,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        UInt32 size = 0;
        if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &devListAddr, 0, NULL, &size) != noErr || size == 0) {
            return strdup("[]");
        }
        UInt32 count = size / sizeof(AudioObjectID);
        AudioObjectID *ids = (AudioObjectID *)malloc(size);
        if (!ids) return strdup("[]");
        if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &devListAddr, 0, NULL, &size, ids) != noErr) {
            free(ids);
            return strdup("[]");
        }

        NSMutableArray *result = [NSMutableArray array];
        for (UInt32 i = 0; i < count; i++) {
            AudioObjectID devID = ids[i];
            UInt32 outCh = get_output_channel_count(devID);
            if (outCh == 0) continue;

            NSString *uid = get_device_uid_string(devID);
            NSString *name = get_device_name_string(devID);
            if (uid == nil || is_excluded_virtual_device(devID, uid)) {
                continue;
            }

            NSNumber *vol = get_device_volume_ns(devID);
            NSDictionary *entry = @{
                @"id": @(devID),
                @"uid": uid,
                @"name": name ?: @"Output Device",
                @"transport": transport_type_string(devID),
                @"sampleRate": @(get_device_sample_rate(devID)),
                @"outputChannels": @(outCh),
                @"isAlive": get_device_is_alive(devID) ? @YES : @NO,
                @"isDefault": (devID == defaultID) ? @YES : @NO,
                @"hardwareVolume": vol ?: [NSNull null],
                @"isMuted": get_device_muted(devID) ? @YES : @NO,
                @"canMute": device_can_mute(devID) ? @YES : @NO,
                @"isHeadphones": device_is_headphones(devID) ? @YES : @NO,
            };
            [result addObject:entry];
        }
        free(ids);

        NSData *jsonData = [NSJSONSerialization dataWithJSONObject:result options:0 error:nil];
        if (!jsonData) return strdup("[]");
        NSString *jsonStr = [[NSString alloc] initWithData:jsonData encoding:NSUTF8StringEncoding];
        return copy_nsstring_utf8(jsonStr);
    }
}

bool enoia_audio_any_other_process_active(void) {
    @autoreleasepool {
        AudioObjectPropertyAddress addr = {
            kAudioHardwarePropertyProcessObjectList,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        UInt32 size = 0;
        if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &addr, 0, NULL, &size) != noErr || size == 0) {
            return false;
        }
        UInt32 count = size / sizeof(AudioObjectID);
        AudioObjectID *procs = (AudioObjectID *)malloc(size);
        if (!procs) return false;
        if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &size, procs) != noErr) {
            free(procs);
            return false;
        }

        pid_t selfPid = getpid();
        bool active = false;
        for (UInt32 i = 0; i < count; i++) {
            pid_t pid = 0;
            UInt32 pidSize = sizeof(pid);
            AudioObjectPropertyAddress pidAddr = {
                kAudioProcessPropertyPID,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            if (AudioObjectGetPropertyData(procs[i], &pidAddr, 0, NULL, &pidSize, &pid) != noErr) {
                continue;
            }
            if (pid == selfPid) continue;

            UInt32 runningOut = 0;
            UInt32 runSize = sizeof(runningOut);
            AudioObjectPropertyAddress runAddr = {
                kAudioProcessPropertyIsRunningOutput,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            if (AudioObjectGetPropertyData(procs[i], &runAddr, 0, NULL, &runSize, &runningOut) == noErr && runningOut != 0) {
                active = true;
                break;
            }
        }
        free(procs);
        return active;
    }
}

// -----------------------------------------------------------------------------
// Zero-Lock HAL & Workspace Event Listeners
// -----------------------------------------------------------------------------

static OSStatus hal_global_listener(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress *inAddresses,
    void *inClientData
) {
    (void)inObjectID;
    (void)inClientData;
    for (UInt32 i = 0; i < inNumberAddresses; i++) {
        if (inAddresses[i].mSelector == kAudioHardwarePropertyDefaultOutputDevice) {
            enoia_rust_on_hal_event(ENOIA_HAL_DEFAULT_OUTPUT_CHANGED, 0);
        } else if (inAddresses[i].mSelector == kAudioHardwarePropertyDevices) {
            enoia_rust_on_hal_event(ENOIA_HAL_DEVICES_CHANGED, 0);
        }
    }
    return noErr;
}

static OSStatus hal_device_listener(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress *inAddresses,
    void *inClientData
) {
    (void)inClientData;
    for (UInt32 i = 0; i < inNumberAddresses; i++) {
        AudioObjectPropertySelector sel = inAddresses[i].mSelector;
        if (sel == kAudioDevicePropertyDeviceIsAlive) {
            enoia_rust_on_hal_event(ENOIA_HAL_DEVICE_DIED, inObjectID);
        } else if (sel == kAudioDevicePropertyNominalSampleRate) {
            enoia_rust_on_hal_event(ENOIA_HAL_SAMPLE_RATE_CHANGED, inObjectID);
        } else if (sel == kAudioDevicePropertyStreams) {
            enoia_rust_on_hal_event(ENOIA_HAL_STREAMS_CHANGED, inObjectID);
        } else if (sel == kAudioHardwareServiceDeviceProperty_VirtualMainVolume ||
                   sel == kAudioDevicePropertyVolumeScalar || sel == kAudioDevicePropertyMute) {
            enoia_rust_on_hal_event(ENOIA_HAL_VOLUME_CHANGED, inObjectID);
        } else if (sel == kAudioDeviceProcessorOverload) {
            enoia_rust_on_hal_event(ENOIA_HAL_OVERLOAD, inObjectID);
        }
    }
    return noErr;
}

void enoia_audio_register_global_listeners(void) {
    if (gGlobalListenersRegistered) return;
    gGlobalListenersRegistered = YES;

    AudioObjectPropertyAddress defOut = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectAddPropertyListener(kAudioObjectSystemObject, &defOut, hal_global_listener, NULL);

    AudioObjectPropertyAddress devList = {
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectAddPropertyListener(kAudioObjectSystemObject, &devList, hal_global_listener, NULL);

    NSNotificationCenter *wsNC = [[NSWorkspace sharedWorkspace] notificationCenter];
    [wsNC addObserverForName:NSWorkspaceWillSleepNotification
                      object:nil
                       queue:nil
                  usingBlock:^(NSNotification * _Nonnull note) {
        (void)note;
        enoia_rust_on_hal_event(ENOIA_HAL_WILL_SLEEP, 0);
    }];
    [wsNC addObserverForName:NSWorkspaceDidWakeNotification
                      object:nil
                       queue:nil
                  usingBlock:^(NSNotification * _Nonnull note) {
        (void)note;
        enoia_rust_on_hal_event(ENOIA_HAL_DID_WAKE, 0);
    }];
}

static OSStatus hal_tap_format_listener(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress *inAddresses,
    void *inClientData
) {
    (void)inAddresses;
    (void)inClientData;
    for (UInt32 i = 0; i < inNumberAddresses; i++) {
        if (inAddresses[i].mSelector == kAudioTapPropertyFormat) {
            AudioStreamBasicDescription fmt = {0};
            UInt32 sz = sizeof(fmt);
            AudioObjectPropertyAddress fmtAddr = {
                kAudioTapPropertyFormat,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            if (AudioObjectGetPropertyData(inObjectID, &fmtAddr, 0, NULL, &sz, &fmt) == noErr &&
                fmt.mSampleRate > 0.0) {
                gTapSampleRate = (double)fmt.mSampleRate;
            }
        }
    }
    return noErr;
}

// Volume (as in get_device_volume_ns) and mute of the output device: volume keys, Control Center, other apps.
static void set_volume_listeners(AudioObjectID dev, BOOL on) {
    const AudioObjectPropertyAddress addrs[] = {
        { kAudioHardwareServiceDeviceProperty_VirtualMainVolume, kAudioObjectPropertyScopeOutput, kAudioObjectPropertyElementMain },
        { kAudioDevicePropertyVolumeScalar, kAudioObjectPropertyScopeOutput, kAudioObjectPropertyElementMain },
        { kAudioDevicePropertyVolumeScalar, kAudioObjectPropertyScopeOutput, 1 },
        { kAudioDevicePropertyMute, kAudioObjectPropertyScopeOutput, kAudioObjectPropertyElementMain },
    };
    for (size_t i = 0; i < sizeof(addrs) / sizeof(addrs[0]); i++) {
        if (!on) {
            AudioObjectRemovePropertyListener(dev, &addrs[i], hal_device_listener, NULL);
        } else if (AudioObjectHasProperty(dev, &addrs[i])) {
            AudioObjectAddPropertyListener(dev, &addrs[i], hal_device_listener, NULL);
        }
    }
}

static void register_session_listeners(AudioObjectID targetDev, AudioObjectID tapID) {
    if (gSessionListenersRegistered) return;
    gSessionListenersRegistered = YES;

    AudioObjectPropertyAddress aliveAddr = {
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress srAddr = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress streamsAddr = {
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress tapFmtAddr = {
        kAudioTapPropertyFormat,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };

    if (targetDev != kAudioObjectUnknown) {
        AudioObjectAddPropertyListener(targetDev, &aliveAddr, hal_device_listener, NULL);
        AudioObjectAddPropertyListener(targetDev, &srAddr, hal_device_listener, NULL);
        AudioObjectAddPropertyListener(targetDev, &streamsAddr, hal_device_listener, NULL);
        set_volume_listeners(targetDev, YES);
    }
    if (tapID != kAudioObjectUnknown) {
        AudioObjectAddPropertyListener(tapID, &tapFmtAddr, hal_tap_format_listener, NULL);
    }
}

static void unregister_session_listeners(AudioObjectID targetDev, AudioObjectID tapID) {
    if (!gSessionListenersRegistered) return;
    gSessionListenersRegistered = NO;

    AudioObjectPropertyAddress aliveAddr = {
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress srAddr = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress streamsAddr = {
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeOutput,
        kAudioObjectPropertyElementMain
    };
    AudioObjectPropertyAddress tapFmtAddr = {
        kAudioTapPropertyFormat,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };

    if (targetDev != kAudioObjectUnknown) {
        AudioObjectRemovePropertyListener(targetDev, &aliveAddr, hal_device_listener, NULL);
        AudioObjectRemovePropertyListener(targetDev, &srAddr, hal_device_listener, NULL);
        AudioObjectRemovePropertyListener(targetDev, &streamsAddr, hal_device_listener, NULL);
        set_volume_listeners(targetDev, NO);
    }
    if (tapID != kAudioObjectUnknown) {
        AudioObjectRemovePropertyListener(tapID, &tapFmtAddr, hal_tap_format_listener, NULL);
    }
}

// -----------------------------------------------------------------------------
// Stage 1 (Tap Input IOProc) & Stage 2 (AUHAL Output Render Callback)
// -----------------------------------------------------------------------------

static OSStatus enoia_tap_input_ioproc(
    AudioObjectID inDevice,
    const AudioTimeStamp *inNow,
    const AudioBufferList *inInputData,
    const AudioTimeStamp *inInputTime,
    AudioBufferList *outOutputData,
    const AudioTimeStamp *inOutputTime,
    void *inClientData
) {
    (void)inDevice;
    (void)inNow;
    (void)inInputTime;
    (void)outOutputData;
    (void)inOutputTime;

    if (inClientData == NULL || inInputData == NULL || inInputData->mNumberBuffers == 0) {
        return noErr;
    }

    const AudioBuffer *b0 = &inInputData->mBuffers[0];
    if (b0->mData == NULL || b0->mDataByteSize == 0 || b0->mNumberChannels == 0) {
        return noErr;
    }

    size_t frames = (size_t)b0->mDataByteSize / ((size_t)b0->mNumberChannels * sizeof(float));
    if (frames == 0) return noErr;
    if (frames > ENOIA_MAX_SCRATCH_FRAMES) {
        frames = ENOIA_MAX_SCRATCH_FRAMES;
    }

    const float *inL = NULL;
    const float *inR = NULL;
    size_t inStride = 1;

    if (b0->mNumberChannels >= 2) {
        const float *p = (const float *)b0->mData;
        inL = p;
        inR = p + 1;
        inStride = b0->mNumberChannels;
    } else if (inInputData->mNumberBuffers >= 2) {
        const AudioBuffer *b1 = &inInputData->mBuffers[1];
        inL = (const float *)b0->mData;
        inR = (b1->mData != NULL && b1->mDataByteSize > 0) ? (const float *)b1->mData : inL;
        inStride = 1;
    } else {
        inL = (const float *)b0->mData;
        inR = inL;
        inStride = 1;
    }

    enoia_rust_push_tap_audio(inClientData, inL, inR, inStride, frames, gTapSampleRate);
    return noErr;
}

static OSStatus enoia_output_render_cb(
    void *inRefCon,
    AudioUnitRenderActionFlags *ioActionFlags,
    const AudioTimeStamp *inTimeStamp,
    UInt32 inBusNumber,
    UInt32 inNumberFrames,
    AudioBufferList *ioData
) {
    (void)ioActionFlags;
    (void)inTimeStamp;
    (void)inBusNumber;

    if (inRefCon == NULL || ioData == NULL || ioData->mNumberBuffers < 2 || inNumberFrames == 0) {
        return noErr;
    }
    float *outL = (float *)ioData->mBuffers[0].mData;
    float *outR = (float *)ioData->mBuffers[1].mData;
    if (outL == NULL || outR == NULL) {
        return noErr;
    }

    enoia_rust_render_output_audio(inRefCon, outL, outR, (size_t)inNumberFrames, gOutputSampleRate);
    return noErr;
}

// -----------------------------------------------------------------------------
// Decoupled Two-Stage Tap + AUHAL Output Lifecycle
// -----------------------------------------------------------------------------

static AudioObjectID query_self_process_audio_object(void) {
    pid_t selfPid = getpid();
    AudioObjectID procObjID = kAudioObjectUnknown;
    UInt32 size = sizeof(procObjID);
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, sizeof(selfPid), &selfPid, &size, &procObjID);
    return procObjID;
}

// The caller holds session_lock().
static void stop_session_locked(void) {
    @autoreleasepool {
        unregister_session_listeners(gTargetDeviceID, gTapID);

        // Stop Stage 1 (Tap) first so CATapMutedWhenTapped immediately restores dry system audio
        if (gAggDeviceID != kAudioObjectUnknown && gIOProcID != NULL) {
            AudioDeviceStop(gAggDeviceID, gIOProcID);
            AudioDeviceDestroyIOProcID(gAggDeviceID, gIOProcID);
            gIOProcID = NULL;
        }
        if (gAggDeviceID != kAudioObjectUnknown) {
            AudioHardwareDestroyAggregateDevice(gAggDeviceID);
            gAggDeviceID = kAudioObjectUnknown;
        }
        if (gTapID != kAudioObjectUnknown) {
            AudioHardwareDestroyProcessTap(gTapID);
            gTapID = kAudioObjectUnknown;
        }

        // Stop & dispose Stage 2 (AUHAL Output Unit)
        if (gOutputUnit != NULL) {
            AudioOutputUnitStop(gOutputUnit);
            AudioUnitUninitialize(gOutputUnit);
            AudioComponentInstanceDispose(gOutputUnit);
            gOutputUnit = NULL;
        }

        gTargetDeviceID = kAudioObjectUnknown;
    }
}

// The caller holds session_lock().
static int32_t start_session_locked(
    const char *target_uid_utf8,
    void *dsp_ctx,
    double *out_sample_rate,
    uint32_t *out_target_device_id
) {
    @autoreleasepool {
        stop_session_locked();

        if (!target_uid_utf8 || !dsp_ctx) return -50;
        NSString *targetUID = [NSString stringWithUTF8String:target_uid_utf8];
        AudioObjectID targetDevID = find_device_id_by_uid(targetUID);
        if (targetDevID == kAudioObjectUnknown || !get_device_is_alive(targetDevID)) {
            return -10851;
        }

        gDspCtx = dsp_ctx;
        gTargetDeviceID = targetDevID;
        if (out_target_device_id) {
            *out_target_device_id = targetDevID;
        }

        // 1. Setup Stage 2: HALOutput AudioUnit bound directly to targetDevID
        AudioComponentDescription desc = {
            kAudioUnitType_Output,
            kAudioUnitSubType_HALOutput,
            kAudioUnitManufacturer_Apple,
            0,
            0
        };
        AudioComponent comp = AudioComponentFindNext(NULL, &desc);
        if (comp == NULL) {
            stop_session_locked();
            return -10;
        }
        OSStatus err = AudioComponentInstanceNew(comp, &gOutputUnit);
        if (err != noErr || gOutputUnit == NULL) {
            stop_session_locked();
            return (int32_t)(err != noErr ? err : -11);
        }

        UInt32 disableInput = 0;
        err = AudioUnitSetProperty(
            gOutputUnit,
            kAudioOutputUnitProperty_EnableIO,
            kAudioUnitScope_Input,
            1,
            &disableInput,
            sizeof(disableInput)
        );
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        UInt32 enableOutput = 1;
        err = AudioUnitSetProperty(
            gOutputUnit,
            kAudioOutputUnitProperty_EnableIO,
            kAudioUnitScope_Output,
            0,
            &enableOutput,
            sizeof(enableOutput)
        );
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        err = AudioUnitSetProperty(
            gOutputUnit,
            kAudioOutputUnitProperty_CurrentDevice,
            kAudioUnitScope_Global,
            0,
            &targetDevID,
            sizeof(targetDevID)
        );
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        Float64 outSR = get_device_sample_rate(targetDevID);
        Float64 auSR = 0.0;
        UInt32 auSRSize = sizeof(auSR);
        if (AudioUnitGetProperty(gOutputUnit, kAudioUnitProperty_SampleRate, kAudioUnitScope_Output, 0, &auSR, &auSRSize) == noErr &&
            auSR > 0.0) {
            outSR = auSR;
        }
        gOutputSampleRate = (double)outSR;

        UInt32 maxFrames = 4096;
        AudioUnitSetProperty(
            gOutputUnit,
            kAudioUnitProperty_MaximumFramesPerSlice,
            kAudioUnitScope_Global,
            0,
            &maxFrames,
            sizeof(maxFrames)
        );

        AudioStreamBasicDescription outFmt = {0};
        outFmt.mSampleRate = outSR;
        outFmt.mFormatID = kAudioFormatLinearPCM;
        outFmt.mFormatFlags = kAudioFormatFlagsNativeFloatPacked | kAudioFormatFlagIsNonInterleaved;
        outFmt.mBytesPerPacket = sizeof(float);
        outFmt.mFramesPerPacket = 1;
        outFmt.mBytesPerFrame = sizeof(float);
        outFmt.mChannelsPerFrame = 2;
        outFmt.mBitsPerChannel = 32;

        err = AudioUnitSetProperty(
            gOutputUnit,
            kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Input,
            0,
            &outFmt,
            sizeof(outFmt)
        );
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        AURenderCallbackStruct cbStruct = {0};
        cbStruct.inputProc = enoia_output_render_cb;
        cbStruct.inputProcRefCon = dsp_ctx;
        err = AudioUnitSetProperty(
            gOutputUnit,
            kAudioUnitProperty_SetRenderCallback,
            kAudioUnitScope_Input,
            0,
            &cbStruct,
            sizeof(cbStruct)
        );
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        err = AudioUnitInitialize(gOutputUnit);
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        // 2. Setup Stage 1: Global Process Tap excluding ourselves + Tap-ONLY Private Aggregate Device
        AudioObjectID selfProcObjID = query_self_process_audio_object();
        NSArray<NSNumber *> *excludeProcs = (selfProcObjID != kAudioObjectUnknown)
            ? @[@(selfProcObjID)]
            : @[];

        CATapDescription *tapDesc = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:excludeProcs];
        tapDesc.name = @"Enoia EQ System Tap";
        tapDesc.UUID = [NSUUID UUID];
        tapDesc.privateTap = YES;
        tapDesc.muteBehavior = CATapMutedWhenTapped;

        err = AudioHardwareCreateProcessTap(tapDesc, &gTapID);
        if (err != noErr || gTapID == kAudioObjectUnknown) {
            stop_session_locked();
            return (int32_t)(err != noErr ? err : -1);
        }

        CFStringRef tapUIDRef = NULL;
        UInt32 tapUIDSize = sizeof(tapUIDRef);
        AudioObjectPropertyAddress tapUIDAddr = {
            kAudioTapPropertyUID,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        err = AudioObjectGetPropertyData(gTapID, &tapUIDAddr, 0, NULL, &tapUIDSize, &tapUIDRef);
        if (err != noErr || tapUIDRef == NULL) {
            stop_session_locked();
            return (int32_t)(err != noErr ? err : -2);
        }
        NSString *tapUID = (__bridge_transfer NSString *)tapUIDRef;

        AudioStreamBasicDescription tapFmt = {0};
        UInt32 tapFmtSize = sizeof(tapFmt);
        AudioObjectPropertyAddress tapFmtAddr = {
            kAudioTapPropertyFormat,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        if (AudioObjectGetPropertyData(gTapID, &tapFmtAddr, 0, NULL, &tapFmtSize, &tapFmt) == noErr &&
            tapFmt.mSampleRate > 0.0) {
            gTapSampleRate = (double)tapFmt.mSampleRate;
        } else {
            gTapSampleRate = gOutputSampleRate;
        }

        // Tap-ONLY Private Aggregate Device (NO subdevices -> zero clock race with Bluetooth!)
        NSString *aggUID = [NSString stringWithFormat:@"local.enoia.eq.tap.%@", [[NSUUID UUID] UUIDString]];
        NSDictionary *aggDesc = @{
            @kAudioAggregateDeviceNameKey: @"Enoia EQ Tap",
            @kAudioAggregateDeviceUIDKey: aggUID,
            @kAudioAggregateDeviceIsPrivateKey: @YES,
            @kAudioAggregateDeviceIsStackedKey: @NO,
            @kAudioAggregateDeviceTapAutoStartKey: @YES,
            @kAudioAggregateDeviceTapListKey: @[
                @{
                    @kAudioSubTapUIDKey: tapUID,
                    @kAudioSubTapDriftCompensationKey: @NO
                }
            ]
        };

        err = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggDesc, &gAggDeviceID);
        if (err != noErr || gAggDeviceID == kAudioObjectUnknown) {
            stop_session_locked();
            return (int32_t)(err != noErr ? err : -3);
        }

        err = AudioDeviceCreateIOProcID(gAggDeviceID, enoia_tap_input_ioproc, dsp_ctx, &gIOProcID);
        if (err != noErr || gIOProcID == NULL) {
            stop_session_locked();
            return (int32_t)(err != noErr ? err : -4);
        }

        if (out_sample_rate) {
            *out_sample_rate = gOutputSampleRate;
        }

        register_session_listeners(targetDevID, gTapID);

        err = AudioOutputUnitStart(gOutputUnit);
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        err = AudioDeviceStart(gAggDeviceID, gIOProcID);
        if (err != noErr) {
            stop_session_locked();
            return (int32_t)err;
        }

        return noErr;
    }
}

void enoia_audio_stop_session(void) {
    dispatch_semaphore_wait(session_lock(), DISPATCH_TIME_FOREVER);
    stop_session_locked();
    dispatch_semaphore_signal(session_lock());
}

int32_t enoia_audio_start_session(
    const char *target_uid_utf8,
    void *dsp_ctx,
    double *out_sample_rate,
    uint32_t *out_target_device_id
) {
    dispatch_semaphore_wait(session_lock(), DISPATCH_TIME_FOREVER);
    int32_t err = gQuitting ? -128 : start_session_locked(target_uid_utf8, dsp_ctx, out_sample_rate, out_target_device_id);
    dispatch_semaphore_signal(session_lock());
    return err;
}

void enoia_audio_shutdown(void) {
    gQuitting = true;
    // On a timeout CoreAudio hangs in the other thread; macOS then cleans up when the process ends.
    if (dispatch_semaphore_wait(session_lock(), dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)) != 0) return;
    stop_session_locked();
    dispatch_semaphore_signal(session_lock());
}

void enoia_open_audio_capture_settings(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSURL *url = [NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture"];
        if (![[NSWorkspace sharedWorkspace] openURL:url]) {
            NSURL *fallback = [NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy"];
            [[NSWorkspace sharedWorkspace] openURL:fallback];
        }
    });
}

// -----------------------------------------------------------------------------
// AppKit Window + Menu Bar NSStatusItem + WKWebView
// -----------------------------------------------------------------------------

@interface EnoiaSchemeHandler : NSObject <WKURLSchemeHandler>
@end

@implementation EnoiaSchemeHandler
- (void)webView:(WKWebView *)webView startURLSchemeTask:(id<WKURLSchemeTask>)urlSchemeTask {
    (void)webView;
    NSURL *url = urlSchemeTask.request.URL;
    NSString *path = url.path ?: @"/index.html";
    if ([path isEqualToString:@""] || [path isEqualToString:@"/"]) {
        path = @"/index.html";
    }
    if ([path hasPrefix:@"/"]) {
        path = [path substringFromIndex:1];
    }

    const uint8_t *bytes = NULL;
    size_t len = 0;
    const char *mime = NULL;
    if (!enoia_rust_get_asset([path UTF8String], &bytes, &len, &mime)) {
        NSError *err = [NSError errorWithDomain:NSURLErrorDomain code:NSURLErrorFileDoesNotExist userInfo:nil];
        [urlSchemeTask didFailWithError:err];
        return;
    }

    NSString *mimeStr = mime ? [NSString stringWithUTF8String:mime] : @"application/octet-stream";
    NSDictionary *headers = @{
        @"Content-Type": mimeStr,
        @"Access-Control-Allow-Origin": @"*",
        @"Cache-Control": @"no-cache"
    };
    NSHTTPURLResponse *resp = [[NSHTTPURLResponse alloc] initWithURL:url
                                                          statusCode:200
                                                         HTTPVersion:@"HTTP/1.1"
                                                        headerFields:headers];
    NSData *data = [NSData dataWithBytesNoCopy:(void *)bytes length:len freeWhenDone:NO];
    [urlSchemeTask didReceiveResponse:resp];
    [urlSchemeTask didReceiveData:data];
    [urlSchemeTask didFinish];
}

- (void)webView:(WKWebView *)webView stopURLSchemeTask:(id<WKURLSchemeTask>)urlSchemeTask {
    (void)webView;
    (void)urlSchemeTask;
}
@end

// -----------------------------------------------------------------------------
// Open at login (SMAppService). The calls go to another process and may be slow:
// they run on one serial background queue, never on the main thread.
// -----------------------------------------------------------------------------

static dispatch_queue_t login_queue(void) {
    static dispatch_queue_t q;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ q = dispatch_queue_create("local.enoia.eq.login-item", DISPATCH_QUEUE_SERIAL); });
    return q;
}

static void report_login_item(NSString *error) {
    NSURL *app = [NSBundle mainBundle].bundleURL;
    BOOL bundled = [app.pathExtension isEqualToString:@"app"];
    NSNumber *internal = nil;
    [app getResourceValue:&internal forKey:NSURLVolumeIsInternalKey error:nil];
    enoia_rust_on_login_item(bundled ? (int32_t)SMAppService.mainAppService.status : -1,
                             internal != nil && !internal.boolValue, error.UTF8String);
}

void enoia_login_item_refresh(void) { dispatch_async(login_queue(), ^{ report_login_item(nil); }); }

void enoia_login_item_set(bool enabled) {
    dispatch_async(login_queue(), ^{
        SMAppService *svc = SMAppService.mainAppService;
        NSError *err = nil;
        if (enabled) [svc registerAndReturnError:&err]; else [svc unregisterAndReturnError:&err];
        SMAppServiceStatus st = svc.status;
        BOOL blocked = enabled && st == SMAppServiceStatusRequiresApproval;
        BOOL done = blocked || (enabled ? st == SMAppServiceStatusEnabled : st != SMAppServiceStatusEnabled);
        if (blocked) dispatch_async(dispatch_get_main_queue(), ^{ [SMAppService openSystemSettingsLoginItems]; });
        report_login_item(done ? nil : (err.localizedDescription ?: @"macOS did not give a reason"));
    });
}

// True when macOS started the app because the user logged in. The event is gone after launch,
// so this must be asked at the top of applicationDidFinishLaunching:.
static BOOL launched_as_login_item(void) {
    NSAppleEventDescriptor *ev = [[NSAppleEventManager sharedAppleEventManager] currentAppleEvent];
    return ev.eventID == kAEOpenApplication &&
           [ev paramDescriptorForKeyword:keyAEPropData].enumCodeValue == keyAELaunchedAsLogInItem;
}

// Same values as --ground in styles.css. theme: 0 light, 1 dark, 2 auto.
static NSColor *page_background(int32_t theme) {
    NSColor *light = [NSColor colorWithSRGBRed:0xff / 255.0 green:0xff / 255.0 blue:0xff / 255.0 alpha:1];
    NSColor *dark = [NSColor colorWithSRGBRed:0x0a / 255.0 green:0x0a / 255.0 blue:0x0a / 255.0 alpha:1];
    if (theme != 2) return theme == 1 ? dark : light;
    return [NSColor colorWithName:nil dynamicProvider:^NSColor *(NSAppearance *a) {
        NSAppearanceName n = [a bestMatchFromAppearancesWithNames:@[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]];
        return [n isEqualToString:NSAppearanceNameDarkAqua] ? dark : light;
    }];
}

// Rounded surface of the popover. updateLayer runs again when macOS switches light/dark.
@interface EnoiaPanelView : NSView
@property (nonatomic, strong) NSColor *fill;
@end

@implementation EnoiaPanelView
- (BOOL)wantsUpdateLayer { return YES; }
- (void)updateLayer {
    [self.effectiveAppearance performAsCurrentDrawingAppearance:^{
        self.layer.backgroundColor = self.fill.CGColor;
    }];
}
- (void)setFill:(NSColor *)fill { _fill = fill; self.needsDisplay = YES; }
@end

@interface EnoiaAppDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate, WKScriptMessageHandler, WKNavigationDelegate>
@property (nonatomic, assign) int32_t theme;
// `window` is the window that holds the web view right now: the main window, or the popover panel.
@property (nonatomic, strong) NSWindow *window;
@property (nonatomic, strong) NSWindow *mainWindow;
@property (nonatomic, strong) NSPanel *panel;
@property (nonatomic, assign) BOOL popoverMode;
@property (nonatomic, assign) NSSize contentSize;
@property (nonatomic, assign) NSSize contentMin;
@property (nonatomic, assign) NSRect anchorArea;
@property (nonatomic, assign) CGFloat anchorX;
@property (nonatomic, strong) id clickMonitor;
@property (nonatomic, assign) BOOL showWhenLoaded;
@property (nonatomic, assign) BOOL popoverAfterFullScreen;
@property (nonatomic, assign) NSTimeInterval pageEndsSince; // see webViewWebContentProcessDidTerminate
@property (nonatomic, assign) int pageEnds;
@property (nonatomic, strong) WKWebView *webView;
@property (nonatomic, strong) NSStatusItem *statusItem;
@property (nonatomic, strong) NSMenu *trayMenu;
@property (nonatomic, copy) NSString *appTitle;
- (void)showMainWindow;
- (void)showPopover;
- (void)hidePopover;
- (void)switchToPopover:(BOOL)on;
- (void)applyContentSize;
- (void)applyTheme:(int32_t)theme;
- (void)applyAlwaysOnTop:(BOOL)on;
@end

static EnoiaAppDelegate *gAppDelegate = nil;

@interface EnoiaPanel : NSPanel
@end

@implementation EnoiaPanel
- (BOOL)canBecomeKeyWindow { return YES; }   // borderless windows refuse the keyboard otherwise
- (BOOL)canBecomeMainWindow { return NO; }
- (void)performClose:(id)sender { (void)sender; [gAppDelegate hidePopover]; }
- (void)miniaturize:(id)sender { (void)sender; [gAppDelegate hidePopover]; } // or it would land in the Dock
// A borderless window is not "closable" for AppKit, which would grey out Cmd+W and Cmd+M.
- (BOOL)validateMenuItem:(NSMenuItem *)item {
    if (item.action == @selector(performClose:) || item.action == @selector(miniaturize:)) return YES;
    return [super validateMenuItem:item];
}
@end

@implementation EnoiaAppDelegate

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    BOOL loginLaunch = launched_as_login_item();
    EnoiaUiPrefs prefs = {0};
    enoia_rust_get_ui_prefs(&prefs);
    self.theme = prefs.theme;
    [self setupMainMenu];
    [self setupStatusItem];
    [self setupWindow];
    [self applyAlwaysOnTop:prefs.always_on_top];
    if (prefs.popover) [self switchToPopover:YES]; // nothing is shown yet, so nothing flashes
    [self loadApp];
    // A login start keeps the window hidden. The page still loads in it, so audio, tray and settings
    // work as they do with the window closed.
    if (loginLaunch) {
        enoia_rust_on_window_visibility(false);
    } else if (self.popoverMode) {
        self.showWhenLoaded = YES; // the icon has no position any earlier
    } else {
        [self showMainWindow];
    }
}

- (void)applicationDidChangeScreenParameters:(NSNotification *)notification {
    (void)notification;
    [self hidePopover]; // a display was plugged in or removed
}

- (void)webView:(WKWebView *)webView didFinishNavigation:(WKNavigation *)navigation {
    (void)webView; (void)navigation;
    if (self.showWhenLoaded) {
        self.showWhenLoaded = NO;
        [self showPopover];
    }
}

// macOS may end the page's process (memory pressure, a crash); the window would stay blank. The page is loaded again and
// asks for the whole state itself. If the process ends more than 3 times in a minute, "Reload Interface" is left to the user.
- (void)webViewWebContentProcessDidTerminate:(WKWebView *)webView {
    (void)webView;
    NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
    if (now - self.pageEndsSince > 60.0) {
        self.pageEndsSince = now;
        self.pageEnds = 0;
    }
    self.pageEnds += 1;
    if (self.pageEnds <= 3) [self loadApp];
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    (void)sender;
    if (!flag) {
        [self showMainWindow];
    }
    return YES;
}

- (BOOL)windowShouldClose:(NSWindow *)sender {
    // Keep running cleanly in the Menu Bar instead of quitting
    [sender orderOut:nil];
    enoia_rust_on_window_visibility(false);
    return NO;
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    enoia_rust_on_app_will_terminate();
    enoia_audio_shutdown();
}

- (void)applyAlwaysOnTop:(BOOL)on {
    self.mainWindow.level = on ? NSFloatingWindowLevel : NSNormalWindowLevel;
    // A window above the normal level would otherwise vanish in Mission Control and from Cmd+`
    self.mainWindow.collectionBehavior = on ? (NSWindowCollectionBehaviorManaged | NSWindowCollectionBehaviorParticipatesInCycle)
                                            : NSWindowCollectionBehaviorDefault;
}

- (void)applyTheme:(int32_t)theme {
    self.theme = theme;
    self.mainWindow.backgroundColor = page_background(theme);
    if ([self.panel.contentView isKindOfClass:[EnoiaPanelView class]]) {
        ((EnoiaPanelView *)self.panel.contentView).fill = page_background(theme);
    }
}

// ---- Drop-down window ------------------------------------------------------------------------

- (NSPanel *)makePanel {
    NSRect r = NSMakeRect(0, 0, self.contentSize.width, self.contentSize.height);
    EnoiaPanel *p = [[EnoiaPanel alloc] initWithContentRect:r
                                                  styleMask:(NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel)
                                                    backing:NSBackingStoreBuffered
                                                      defer:NO];
    p.title = self.appTitle ?: @"Enoia EQ"; // read by VoiceOver
    p.releasedWhenClosed = NO;
    p.hidesOnDeactivate = NO;
    p.movable = NO;
    p.opaque = NO;
    p.backgroundColor = [NSColor clearColor];
    p.hasShadow = YES;
    p.level = NSStatusWindowLevel;
    p.delegate = self;
    p.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace | NSWindowCollectionBehaviorTransient |
                           NSWindowCollectionBehaviorIgnoresCycle | NSWindowCollectionBehaviorFullScreenAuxiliary;
    EnoiaPanelView *v = [[EnoiaPanelView alloc] initWithFrame:r];
    v.wantsLayer = YES;
    v.layer.cornerRadius = 12;
    v.layer.masksToBounds = YES;
    v.clipsToBounds = YES;
    v.fill = page_background(self.theme);
    p.contentView = v;
    return p;
}

- (void)switchToPopover:(BOOL)on {
    self.popoverAfterFullScreen = NO;
    if (on == self.popoverMode) return;
    if (on && (self.mainWindow.styleMask & NSWindowStyleMaskFullScreen)) { // leave full screen first
        self.popoverAfterFullScreen = YES;
        [self.mainWindow toggleFullScreen:nil];
        return;
    }
    BOOL wasVisible = self.window.isVisible;
    [self hideHost];
    self.popoverMode = on;
    if (on && !self.panel) self.panel = [self makePanel];
    self.window = on ? self.panel : self.mainWindow;
    self.webView.frame = self.window.contentView.bounds;
    [self.window.contentView addSubview:self.webView]; // also takes it out of the other window
    [self.window makeFirstResponder:self.webView]; // moving the view cleared the first responder
    [self applyContentSize];
    if (wasVisible) [self showMainWindow];
}

- (void)windowDidExitFullScreen:(NSNotification *)notification {
    if (notification.object == self.mainWindow && self.popoverAfterFullScreen) {
        self.popoverAfterFullScreen = NO;
        [self switchToPopover:YES];
    }
}

- (void)hideHost {
    if (self.clickMonitor) {
        [NSEvent removeMonitor:self.clickMonitor];
        self.clickMonitor = nil;
    }
    [self.window orderOut:nil]; // may call windowDidResignKey:, which comes back here once more
    enoia_rust_on_window_visibility(false);
}

- (void)hidePopover {
    if (self.popoverMode) [self hideHost];
}

- (void)applyContentSize {
    if (self.popoverMode) {
        // Hidden: nothing to do, opening computes the frame.
        if (self.panel.isVisible) {
            [self.panel setFrame:[self popoverFrame] display:YES];
            [self.panel invalidateShadow];
        }
        return;
    }
    NSWindow *win = self.mainWindow;
    if (!win) return;
    win.contentMinSize = self.contentMin;
    NSRect oldFrame = win.frame;
    NSRect contentRect = NSMakeRect(0, 0, self.contentSize.width, self.contentSize.height);
    NSRect targetFrame = [win frameRectForContentRect:contentRect];
    CGFloat topY = NSMaxY(oldFrame);
    CGFloat centerX = NSMidX(oldFrame);
    targetFrame.origin.x = centerX - targetFrame.size.width * 0.5;
    targetFrame.origin.y = topY - targetFrame.size.height;

    NSScreen *scr = win.screen ?: [NSScreen mainScreen];
    if (scr) {
        NSRect vis = scr.visibleFrame;
        if (targetFrame.origin.x < vis.origin.x) targetFrame.origin.x = vis.origin.x;
        if (NSMaxX(targetFrame) > NSMaxX(vis)) targetFrame.origin.x = NSMaxX(vis) - targetFrame.size.width;
        if (targetFrame.origin.y < vis.origin.y) targetFrame.origin.y = vis.origin.y;
        if (NSMaxY(targetFrame) > NSMaxY(vis)) targetFrame.origin.y = NSMaxY(vis) - targetFrame.size.height;
    }
    [win setFrame:targetFrame display:YES animate:win.isVisible];
}

- (NSRect)statusButtonRect {
    NSStatusBarButton *b = self.statusItem.button;
    return b.window ? [b.window convertRectToScreen:[b convertRect:b.bounds toView:nil]] : NSZeroRect;
}

// The anchor is taken once per opening, so a mode change keeps the popover in place.
- (void)updateAnchor {
    NSRect icon = [self statusButtonRect];
    NSPoint mouse = [NSEvent mouseLocation];
    NSEventType type = NSApp.currentEvent.type;
    NSScreen *scr = nil;
    if (type == NSEventTypeLeftMouseUp || type == NSEventTypeRightMouseUp) { // a click decides which display
        for (NSScreen *s in NSScreen.screens) if (NSMouseInRect(mouse, s.frame, NO)) scr = s;
    }
    if (!scr) scr = self.statusItem.button.window.screen ?: NSScreen.mainScreen ?: NSScreen.screens.firstObject;
    NSRect vis = scr.visibleFrame;
    // With a hidden menu bar visibleFrame reaches the top edge: keep the bar's height (or the notch) free.
    CGFloat bar = MAX([NSStatusBar systemStatusBar].thickness, scr.safeAreaInsets.top);
    CGFloat top = MIN(NSMaxY(vis), NSMaxY(scr.frame) - bar) - 4;
    self.anchorArea = NSMakeRect(NSMinX(vis) + 8, NSMinY(vis) + 8, NSWidth(vis) - 16, top - NSMinY(vis) - 8);
    BOOL iconHere = NSWidth(icon) > 0 && NSMidX(icon) > NSMinX(scr.frame) && NSMidX(icon) < NSMaxX(scr.frame);
    if (iconHere) self.anchorX = NSMidX(icon);
    else self.anchorX = mouse.y >= top ? mouse.x : NSMaxX(vis); // copy of the icon on another display, or icon hidden
}

- (NSRect)popoverFrame {
    NSRect a = self.anchorArea;
    CGFloat w = MIN(self.contentSize.width, NSWidth(a)), h = MIN(self.contentSize.height, NSHeight(a));
    CGFloat x = MIN(MAX(self.anchorX - w * 0.5, NSMinX(a)), NSMaxX(a) - w);
    return NSMakeRect(round(x), NSMaxY(a) - h, w, h);
}

- (void)showPopover {
    if (!self.popoverMode || !self.panel) return;
    if (self.window.isVisible) { [self.window makeKeyWindow]; return; }
    [self updateAnchor];
    [self.window setFrame:[self popoverFrame] display:YES];
    if (NSApp.isHidden) [NSApp unhideWithoutActivation]; // after Cmd+H
    [self.window makeKeyAndOrderFront:nil];
    [self.panel invalidateShadow];
    [self.window makeFirstResponder:self.webView];
    if (!self.clickMonitor) {
        __weak EnoiaAppDelegate *me = self; // clicks in other apps, the desktop, the Dock; needs no permission for the mouse
        self.clickMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:(NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown)
                                                                   handler:^(NSEvent *e) { (void)e; [me hidePopover]; }];
    }
    enoia_rust_on_window_visibility(true);
}

- (void)windowDidResignKey:(NSNotification *)n {
    if (n.object != self.panel || !self.panel.isVisible) return;
    // Pressing the icon must not close it here, or the click that follows would open it again.
    if ([NSEvent pressedMouseButtons] && NSMouseInRect([NSEvent mouseLocation], [self statusButtonRect], NO)) return;
    [self hidePopover];
}

- (void)showMainWindow {
    if (!self.window) return;
    if (self.popoverMode) { [self showPopover]; return; }
    [self.window makeKeyAndOrderFront:nil];
    [NSApp activateIgnoringOtherApps:YES];
    enoia_rust_on_window_visibility(true);
}

- (void)reportWindowVisibility {
    NSWindow *w = self.window;
    BOOL visible = w && w.isVisible && !w.isMiniaturized &&
                   (w.occlusionState & NSWindowOcclusionStateVisible) != 0;
    enoia_rust_on_window_visibility(visible);
}

- (void)windowDidChangeOcclusionState:(NSNotification *)notification {
    (void)notification;
    [self reportWindowVisibility];
}

- (void)windowDidMiniaturize:(NSNotification *)notification {
    (void)notification;
    [self reportWindowVisibility];
}

- (void)windowDidDeminiaturize:(NSNotification *)notification {
    (void)notification;
    [self reportWindowVisibility];
}

- (void)setupMainMenu {
    NSMenu *mainMenu = [[NSMenu alloc] init];

    NSMenuItem *appMenuItem = [[NSMenuItem alloc] init];
    [mainMenu addItem:appMenuItem];
    NSMenu *appMenu = [[NSMenu alloc] init];
    [appMenu addItemWithTitle:@"Open Enoia EQ" action:@selector(showMainWindow) keyEquivalent:@""];
    [appMenu addItem:[NSMenuItem separatorItem]];
    [appMenu addItemWithTitle:@"Hide Enoia EQ" action:@selector(hide:) keyEquivalent:@"h"];
    [appMenu addItem:[NSMenuItem separatorItem]];
    [appMenu addItemWithTitle:@"Quit Enoia EQ" action:@selector(terminate:) keyEquivalent:@"q"];
    appMenuItem.submenu = appMenu;

    NSMenuItem *editItem = [[NSMenuItem alloc] init];
    [mainMenu addItem:editItem];
    NSMenu *editMenu = [[NSMenu alloc] initWithTitle:@"Edit"];
    [editMenu addItemWithTitle:@"Undo" action:@selector(undo:) keyEquivalent:@"z"];
    [editMenu addItemWithTitle:@"Redo" action:@selector(redo:) keyEquivalent:@"Z"];
    [editMenu addItem:[NSMenuItem separatorItem]];
    [editMenu addItemWithTitle:@"Cut" action:@selector(cut:) keyEquivalent:@"x"];
    [editMenu addItemWithTitle:@"Copy" action:@selector(copy:) keyEquivalent:@"c"];
    [editMenu addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
    [editMenu addItemWithTitle:@"Select All" action:@selector(selectAll:) keyEquivalent:@"a"];
    editItem.submenu = editMenu;

    NSMenuItem *viewItem = [[NSMenuItem alloc] init];
    [mainMenu addItem:viewItem];
    NSMenu *viewMenu = [[NSMenu alloc] initWithTitle:@"View"];
    [viewMenu addItemWithTitle:@"Reload Interface" action:@selector(reloadWebView) keyEquivalent:@"r"];
    viewItem.submenu = viewMenu;

    NSMenuItem *winItem = [[NSMenuItem alloc] init];
    [mainMenu addItem:winItem];
    NSMenu *winMenu = [[NSMenu alloc] initWithTitle:@"Window"];
    [winMenu addItemWithTitle:@"Minimize" action:@selector(miniaturize:) keyEquivalent:@"m"];
    [winMenu addItemWithTitle:@"Close to Menu Bar" action:@selector(performClose:) keyEquivalent:@"w"];
    winItem.submenu = winMenu;

    [NSApp setMainMenu:mainMenu];
}

- (void)reloadWebView {
    [self.webView reloadFromOrigin];
}

// The Enoia logo (LOGO_LARGE, 512 x 512 grid, y down, one path, nonzero winding): the frame's inner square and the
// counters of the O and the A run the other way, so they stay open. Coordinates are copied from the brand source.
static NSBezierPath *enoia_logo_path(void) {
    NSBezierPath *path = [NSBezierPath bezierPath];
    path.windingRule = NSWindingRuleNonZero;
#define M(x, y) [path moveToPoint:NSMakePoint((x), (y))]
#define L(x, y) [path lineToPoint:NSMakePoint((x), (y))]
#define C(x1, y1, x2, y2, x, y) [path curveToPoint:NSMakePoint((x), (y)) \
                                     controlPoint1:NSMakePoint((x1), (y1)) \
                                     controlPoint2:NSMakePoint((x2), (y2))]
#define Z() [path closePath]
    M(0, 0);
    L(512, 0);
    L(512, 512);
    L(0, 512);
    Z();
    M(22.8, 489.2);
    L(489.2, 489.2);
    L(489.2, 22.8);
    L(22.8, 22.8);
    Z();
    M(50.8, 46.5);
    L(74.5, 46.5);
    L(74.5, 299.4);
    L(50.8, 299.4);
    Z();
    M(50.8, 46.5);
    L(112.6, 46.5);
    L(112.6, 59.8);
    L(50.8, 59.8);
    Z();
    M(12, 140.9);
    L(101.8, 140.9);
    L(101.8, 154.2);
    L(12, 154.2);
    Z();
    M(50.8, 286.1);
    L(100, 286.1);
    L(100, 299.4);
    L(50.8, 299.4);
    Z();
    M(91.9, 247.9);
    L(116.1, 247.9);
    L(116.1, 500);
    L(91.9, 500);
    Z();
    M(101.1, 247.9);
    L(121.2, 247.9);
    L(185.6, 500);
    L(165.1, 500);
    Z();
    M(155.3, 184.7);
    L(179.1, 184.7);
    L(179.1, 437.4);
    L(155.3, 437.4);
    Z();
    M(304.6, 256);
    C(304.6, 341.2, 288.1, 385.1, 256, 385.1);
    C(223.9, 385.1, 207.4, 341.2, 207.4, 256);
    C(207.4, 170.8, 223.9, 126.9, 256, 126.9);
    C(288.1, 126.9, 304.6, 170.8, 304.6, 256);
    Z();
    M(278.8, 256);
    C(278.8, 176.4, 271.7, 140.6, 256, 140.6);
    C(240.3, 140.6, 233.2, 176.4, 233.2, 256);
    C(233.2, 335.6, 240.3, 371.4, 256, 371.4);
    C(271.7, 371.4, 278.8, 335.6, 278.8, 256);
    Z();
    M(336.4, 12);
    L(360.2, 12);
    L(360.2, 264.1);
    L(336.4, 264.1);
    Z();
    M(412, 247.9);
    L(431.8, 247.9);
    L(468.1, 500);
    L(375.7, 500);
    Z();
    M(404.7, 404.9);
    L(431.4, 404.9);
    L(417.6, 309);
    Z();
    M(392.1, 500);
    L(444.7, 500);
    L(433.3, 418.2);
    L(403, 418.2);
    Z();
#undef M
#undef L
#undef C
#undef Z
    return path;
}

// Menu bar icon: the logo at 18 x 18 pt as a template image (the menu bar colours it for light and dark). On: full
// strength. Off: about 40 % alpha. Both images are made once.
- (NSImage *)createTrayIconImage:(BOOL)active {
    static NSImage *images[2];
    NSImage *cached = images[active ? 1 : 0];
    if (cached) return cached;
    NSBezierPath *logo = enoia_logo_path();
    CGFloat alpha = active ? 1.0 : 0.4;
    // flipped:YES gives the same y-down coordinates as the logo source, so no mirroring is needed
    NSImage *img = [NSImage imageWithSize:NSMakeSize(18, 18) flipped:YES drawingHandler:^BOOL(NSRect dstRect) {
        NSAffineTransform *t = [NSAffineTransform transform];
        [t scaleXBy:dstRect.size.width / 512.0 yBy:dstRect.size.height / 512.0];
        NSBezierPath *scaled = [t transformBezierPath:logo];
        [[NSColor colorWithWhite:0.0 alpha:alpha] setFill];
        [scaled fill];
        return YES;
    }];
    [img setTemplate:YES];
    images[active ? 1 : 0] = img;
    return img;
}

- (void)setupStatusItem {
    self.statusItem = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    self.statusItem.button.image = [self createTrayIconImage:YES];
    self.statusItem.button.toolTip = @"Enoia EQ";
    self.statusItem.button.target = self;
    self.statusItem.button.action = @selector(onStatusItemClick:);
    [self.statusItem.button sendActionOn:(NSEventMaskLeftMouseUp | NSEventMaskRightMouseUp)];
    self.trayMenu = [[NSMenu alloc] init];

    NSDictionary *initialTray = @{
        @"statusLine": @"Starting up…",
        @"enabled": @YES,
        @"devices": @[],
        @"presets": @[]
    };
    [self rebuildTrayMenu:initialTray];
}

- (void)onStatusItemClick:(id)sender {
    (void)sender;
    NSEvent *ev = [NSApp currentEvent];
    BOOL isRight = (ev != nil) &&
        (ev.type == NSEventTypeRightMouseUp || (ev.modifierFlags & NSEventModifierFlagControl));
    if (isRight) {
        [self hidePopover]; // an open popover closes before the menu
        NSView *btn = self.statusItem.button;
        [self.trayMenu popUpMenuPositioningItem:nil
                                     atLocation:NSMakePoint(0.0, NSHeight(btn.bounds) + 4.0)
                                         inView:btn];
        return;
    }
    if (self.popoverMode) {
        if (self.window.isVisible) [self hidePopover]; else [self showPopover];
        return;
    }
    if (self.window && self.window.isVisible && [NSApp isActive]) {
        [self.window orderOut:nil];
        enoia_rust_on_window_visibility(false);
    } else {
        [self showMainWindow];
    }
}

- (void)onTrayActionItem:(NSMenuItem *)sender {
    NSString *action = sender.representedObject;
    if ([action isEqualToString:@"open_window"]) {
        [self showMainWindow];
        return;
    }
    if ([action isEqualToString:@"quit"]) {
        [NSApp terminate:nil];
        return;
    }
    if (action != nil) {
        enoia_rust_on_tray_action([action UTF8String]);
    }
}

/// Entries have a title and either an action with a check mark or a list of further entries ("items").
- (NSMenu *)menuWithEntries:(NSArray *)entries {
    NSMenu *menu = [[NSMenu alloc] init];
    for (NSDictionary *e in entries) {
        NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:(e[@"title"] ?: @"") action:nil keyEquivalent:@""];
        NSArray *items = e[@"items"];
        if ([items isKindOfClass:[NSArray class]]) {
            item.submenu = [self menuWithEntries:items];
        } else {
            item.action = @selector(onTrayActionItem:);
            item.target = self;
            item.state = [e[@"checked"] boolValue] ? NSControlStateValueOn : NSControlStateValueOff;
            item.representedObject = e[@"action"];
        }
        [menu addItem:item];
    }
    return menu;
}

- (void)rebuildTrayMenu:(NSDictionary *)info {
    NSMenu *menu = self.trayMenu;
    [menu removeAllItems];

    NSString *statusLine = info[@"statusLine"] ?: @"Enoia EQ";
    BOOL enabled = [info[@"enabled"] boolValue];
    NSImage *trayImage = [self createTrayIconImage:enabled];
    if (self.statusItem.button.image != trayImage) self.statusItem.button.image = trayImage;

    NSMenuItem *statusItem = [[NSMenuItem alloc] initWithTitle:statusLine action:nil keyEquivalent:@""];
    statusItem.enabled = NO;
    [menu addItem:statusItem];
    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *openItem = [[NSMenuItem alloc] initWithTitle:@"Open Enoia EQ Window" action:@selector(onTrayActionItem:) keyEquivalent:@""];
    openItem.target = self;
    openItem.representedObject = @"open_window";
    [menu addItem:openItem];

    NSMenuItem *toggleItem = [[NSMenuItem alloc] initWithTitle:(enabled ? @"Turn Equalizer Off" : @"Turn Equalizer On")
                                                        action:@selector(onTrayActionItem:)
                                                 keyEquivalent:@""];
    toggleItem.target = self;
    toggleItem.representedObject = @"toggle_enabled";
    [menu addItem:toggleItem];

    NSMenuItem *reconnItem = [[NSMenuItem alloc] initWithTitle:@"Reconnect"
                                                        action:@selector(onTrayActionItem:)
                                                 keyEquivalent:@""];
    reconnItem.target = self;
    reconnItem.representedObject = @"reconnect";
    [menu addItem:reconnItem];

    NSArray *devices = info[@"devices"];
    if ([devices isKindOfClass:[NSArray class]] && devices.count > 0) {
        NSMenuItem *devParent = [[NSMenuItem alloc] initWithTitle:@"Output Device" action:nil keyEquivalent:@""];
        NSMenu *devSub = [[NSMenu alloc] init];
        for (NSDictionary *d in devices) {
            NSString *name = d[@"name"] ?: @"Device";
            NSString *uid = d[@"uid"] ?: @"";
            BOOL isDef = [d[@"isDefault"] boolValue];
            NSMenuItem *di = [[NSMenuItem alloc] initWithTitle:name action:@selector(onTrayActionItem:) keyEquivalent:@""];
            di.target = self;
            di.state = isDef ? NSControlStateValueOn : NSControlStateValueOff;
            di.representedObject = [NSString stringWithFormat:@"select_device:%@", uid];
            [devSub addItem:di];
        }
        devParent.submenu = devSub;
        [menu addItem:devParent];
    }

    NSArray *presets = info[@"presets"];
    if ([presets isKindOfClass:[NSArray class]] && presets.count > 0) {
        NSMenuItem *preParent = [[NSMenuItem alloc] initWithTitle:@"Presets" action:nil keyEquivalent:@""];
        NSMenu *preSub = [[NSMenu alloc] init];
        for (NSDictionary *p in presets) {
            NSString *name = p[@"name"] ?: @"Preset";
            NSString *pid = p[@"id"] ?: @"";
            BOOL selected = [p[@"selected"] boolValue];
            NSMenuItem *pi = [[NSMenuItem alloc] initWithTitle:name action:@selector(onTrayActionItem:) keyEquivalent:@""];
            pi.target = self;
            pi.state = selected ? NSControlStateValueOn : NSControlStateValueOff;
            pi.representedObject = [NSString stringWithFormat:@"select_preset:%@", pid];
            [preSub addItem:pi];
        }
        preParent.submenu = preSub;
        [menu addItem:preParent];
    }

    NSArray *effects = info[@"effects"];
    if ([effects isKindOfClass:[NSArray class]] && effects.count > 0) {
        NSMenuItem *fxParent = [[NSMenuItem alloc] initWithTitle:@"Effects" action:nil keyEquivalent:@""];
        fxParent.submenu = [self menuWithEntries:effects];
        [menu addItem:fxParent];
    }

    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit Enoia EQ" action:@selector(onTrayActionItem:) keyEquivalent:@"q"];
    quitItem.target = self;
    quitItem.representedObject = @"quit";
    [menu addItem:quitItem];
}

- (void)setupWindow {
    NSRect screen = [NSScreen mainScreen] ? [NSScreen mainScreen].visibleFrame : NSMakeRect(0, 0, 1280, 800);
    CGFloat w = 416.0;
    CGFloat h = 480.0;
    NSRect rect = NSMakeRect(NSMidX(screen) - w * 0.5, NSMidY(screen) - h * 0.5, w, h);
    self.contentSize = NSMakeSize(w, h);
    self.contentMin = NSMakeSize(416.0, 360.0);

    self.window = [[NSWindow alloc] initWithContentRect:rect
                                              styleMask:(NSWindowStyleMaskTitled |
                                                         NSWindowStyleMaskClosable |
                                                         NSWindowStyleMaskMiniaturizable |
                                                         NSWindowStyleMaskResizable)
                                                backing:NSBackingStoreBuffered
                                                  defer:NO];
    self.window.title = self.appTitle ?: @"Enoia EQ";
    self.window.titleVisibility = NSWindowTitleHidden; // the page has the name; the title stays for VoiceOver and the Window menu
    self.window.contentMinSize = NSMakeSize(416.0, 360.0);
    self.window.delegate = self;
    self.window.releasedWhenClosed = NO;
    self.mainWindow = self.window;
    // The web view is transparent: this is what shows until the page has painted. It never touches
    // window.appearance, so the page keeps reading macOS's own light/dark setting.
    self.window.backgroundColor = page_background(self.theme);

    WKWebViewConfiguration *cfg = [[WKWebViewConfiguration alloc] init];
    EnoiaSchemeHandler *schemeHandler = [[EnoiaSchemeHandler alloc] init];
    [cfg setURLSchemeHandler:schemeHandler forURLScheme:@"enoia"];
    [cfg.userContentController addScriptMessageHandler:self name:@"enoia"];

    self.webView = [[WKWebView alloc] initWithFrame:self.window.contentView.bounds configuration:cfg];
    self.webView.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    self.webView.navigationDelegate = self;
    [self.webView setValue:@NO forKey:@"drawsBackground"];

    [self.window.contentView addSubview:self.webView];
}

- (void)loadApp {
    NSURL *url = [NSURL URLWithString:@"enoia://app/index.html"];
    NSURLRequest *req = [NSURLRequest requestWithURL:url
                                         cachePolicy:NSURLRequestReloadIgnoringLocalCacheData
                                     timeoutInterval:10.0];
    [self.webView loadRequest:req];
}

- (void)userContentController:(WKUserContentController *)userContentController
      didReceiveScriptMessage:(WKScriptMessage *)message {
    (void)userContentController;
    if ([message.body isKindOfClass:[NSString class]]) {
        NSString *json = (NSString *)message.body;
        enoia_rust_on_ipc_message([json UTF8String]);
    }
}

@end

void enoia_ui_run(const char *app_title_utf8) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        gAppDelegate = [[EnoiaAppDelegate alloc] init];
        gAppDelegate.appTitle = app_title_utf8 ? [NSString stringWithUTF8String:app_title_utf8] : @"Enoia EQ";
        app.delegate = gAppDelegate;
        [app run];
    }
}

void enoia_ui_eval_js(const char *js_utf8) {
    @autoreleasepool {
        if (!js_utf8) return;
        NSString *js = [NSString stringWithUTF8String:js_utf8];
        if (!js) return;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (gAppDelegate && gAppDelegate.webView) {
                [gAppDelegate.webView evaluateJavaScript:js completionHandler:nil];
            }
        });
    }
}

void enoia_ui_set_theme(int32_t theme) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [gAppDelegate applyTheme:theme];
    });
}

void enoia_ui_set_popover_mode(bool on) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [gAppDelegate switchToPopover:on];
    });
}

void enoia_ui_hide_popover(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [gAppDelegate hidePopover];
    });
}

void enoia_ui_set_always_on_top(bool on) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [gAppDelegate applyAlwaysOnTop:on];
    });
}

void enoia_ui_show_window(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (gAppDelegate) {
            [gAppDelegate showMainWindow];
        }
    });
}

void enoia_ui_set_window_size(double width, double height, double min_width, double min_height) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!gAppDelegate || !gAppDelegate.mainWindow) return;
        gAppDelegate.contentSize = NSMakeSize((CGFloat)width, (CGFloat)height);
        gAppDelegate.contentMin = NSMakeSize((CGFloat)min_width, (CGFloat)min_height);
        [gAppDelegate applyContentSize];
    });
}

void enoia_ui_update_tray(const char *tray_json_utf8) {
    @autoreleasepool {
        if (!tray_json_utf8) return;
        NSString *json = [NSString stringWithUTF8String:tray_json_utf8];
        if (!json) return;
        NSData *data = [json dataUsingEncoding:NSUTF8StringEncoding];
        NSDictionary *dict = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
        if (![dict isKindOfClass:[NSDictionary class]]) return;

        dispatch_async(dispatch_get_main_queue(), ^{
            if (gAppDelegate) {
                [gAppDelegate rebuildTrayMenu:dict];
            }
        });
    }
}
