import AVFoundation
import Foundation
import CoreAudio
import AudioToolbox

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

func check(_ status: OSStatus, _ operation: String) {
    if status != noErr { fail("\(operation): OSStatus \(status)") }
}

let systemID = AudioObjectID(kAudioObjectSystemObject)

func address(_ selector: AudioObjectPropertySelector,
             _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal)
    -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: 0)
}

func propertyString(_ id: AudioDeviceID, _ selector: AudioObjectPropertySelector) -> String {
    var key = address(selector)
    var value: Unmanaged<CFString>?
    var size = UInt32(MemoryLayout.size(ofValue: value))
    check(AudioObjectGetPropertyData(id, &key, 0, nil, &size, &value), "device property")
    guard let string = value else { fail("Missing device property") }
    return string.takeRetainedValue() as String
}

func devices(input: Bool) -> [AudioDeviceID] {
    var key = address(kAudioHardwarePropertyDevices)
    var size: UInt32 = 0
    check(AudioObjectGetPropertyDataSize(systemID, &key, 0, nil, &size), "device count")
    var ids = [AudioDeviceID](repeating: 0, count: Int(size)/4)
    if ids.isEmpty { return [] }
    check(AudioObjectGetPropertyData(systemID, &key, 0, nil, &size, &ids), "devices")
    return ids.filter { id in
        var streams = address(kAudioDevicePropertyStreams,
                              input ? kAudioDevicePropertyScopeInput : kAudioDevicePropertyScopeOutput)
        check(AudioObjectGetPropertyDataSize(id, &streams, 0, nil, &size), "streams")
        return size > 0
    }
}

func device(_ name: String?, input: Bool) -> String {
    let ids = devices(input: input)
    let id: AudioDeviceID
    if let name = name {
        let matches = ids.filter { propertyString($0, kAudioObjectPropertyName) == name }
        guard matches.count == 1, let match = matches.first else {
            fail("Device missing or ambiguous: \(name)")
        }
        id = match
    } else {
        var key = address(kAudioHardwarePropertyDefaultInputDevice)
        var size: UInt32 = 4
        var current: AudioDeviceID = 0
        check(AudioObjectGetPropertyData(systemID, &key, 0, nil, &size, &current), "default input")
        guard ids.contains(current) else { fail("No default microphone available") }
        id = current
    }
    return propertyString(id, kAudioDevicePropertyDeviceUID)
}

struct Options {
    var name: String?
    var number: Double?

    init(input: Bool) {
        let option = input ? "--test-tone" : "--record-rms"
        var args = CommandLine.arguments.dropFirst()
        while let arg = args.popFirst() {
            switch arg {
            case "--list-devices":
                for id in devices(input: input) { print(propertyString(id, kAudioObjectPropertyName)) }
                exit(0)
            case "--device":
                guard let value = args.popFirst() else { fail("Expected device name") }
                name = value
            case option:
                guard let value = args.popFirst(), let n = Double(value),
                      n > 0, n < (input ? 24000 : 86400) else { fail("Invalid \(option)") }
                number = n
            default: fail("Usage: [--list-devices] [--device NAME] [\(option) NUMBER]")
            }
        }
    }
}

func format(_ channels: UInt32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription(mSampleRate: 48000, mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked,
        mBytesPerPacket: channels*2, mFramesPerPacket: 1, mBytesPerFrame: channels*2,
        mChannelsPerFrame: channels, mBitsPerChannel: 16, mReserved: 0)
}

func start(_ queue: AudioQueueRef?, uid: String, input: Bool) -> Never {
    guard let queue = queue else { fail("Missing audio queue") }
    let string = uid as CFString
    var target = Unmanaged.passUnretained(string)
    defer { withExtendedLifetime(string) {} }
    check(AudioQueueSetProperty(queue, kAudioQueueProperty_CurrentDevice,
                                &target, UInt32(MemoryLayout<CFString>.size)), "bind \(uid)")
    let bytes: UInt32 = input ? 960 : 1920
    for _ in 0..<3 {
        var buffer: AudioQueueBufferRef?
        check(AudioQueueAllocateBuffer(queue, bytes, &buffer), "allocate")
        guard let buffer = buffer else { fail("Missing audio buffer") }
        if !input {
            memset(buffer.pointee.mAudioData, 0, Int(bytes))
            buffer.pointee.mAudioDataByteSize = bytes
        }
        check(AudioQueueEnqueueBuffer(queue, buffer, 0, nil), "prime")
    }
    check(AudioQueueStart(queue, nil), "start audio")
    dispatchMain()
}

private var limit = 0
private var count = 0
private var sum = 0.0
private var peak = 0.0

func record(uid: String, seconds: Double? = nil) -> Never {
    switch AVCaptureDevice.authorizationStatus(for: .audio) {
    case .authorized:
        break
    case .notDetermined:
        let timeout = DispatchWorkItem { fail("Timed out waiting for microphone permission") }
        DispatchQueue.main.asyncAfter(deadline: .now() + 30, execute: timeout)
        AVCaptureDevice.requestAccess(for: .audio) { granted in
            guard granted else { fail("Microphone permission denied for this session") }
            timeout.cancel()
            DispatchQueue.main.async { beginRecording(uid: uid, seconds: seconds) }
        }
        dispatchMain()
    default:
        fail("Microphone access denied or restricted. Check Privacy & Security > Microphone")
    }
    beginRecording(uid: uid, seconds: seconds)
}

private func beginRecording(uid: String, seconds: Double?) -> Never {
    if let seconds = seconds {
        limit = max(1, Int(seconds*48000))
        DispatchQueue.global().asyncAfter(deadline: .now() + seconds + 5) {
            fail("Recording timed out. Check input and microphone permissions")
        }
    }
    var stream = format(1)
    var queue: AudioQueueRef?
    check(AudioQueueNewInput(&stream, { _, q, b, _, _, _ in
        let bytes = Int(b.pointee.mAudioDataByteSize)
        let raw = UnsafeRawBufferPointer(start: b.pointee.mAudioData, count: bytes)
        if limit == 0 {
            FileHandle.standardOutput.write(Data(raw))
        } else {
            for sample in raw.bindMemory(to: Int16.self) {
                let value = Double(sample)/32768
                sum += value*value
                peak = max(peak, abs(value))
                count += 1
                if count == limit {
                    let result = "{\"rms\":\(sqrt(sum/Double(count))),\"peak\":\(peak),\"samples\":\(count)}\n"
                    FileHandle.standardOutput.write(Data(result.utf8))
                    exit(0)
                }
            }
        }
        check(AudioQueueEnqueueBuffer(q, b, 0, nil), "capture")
    }, nil, nil, nil, 0, &queue), "create input")
    start(queue, uid: uid, input: true)
}
