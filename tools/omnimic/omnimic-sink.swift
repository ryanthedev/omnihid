import Foundation
import AudioToolbox

@main
struct Sink {
    static var pending: UInt8?
    static var ending = false

    static func fill(_ queue: AudioQueueRef, _ buffer: AudioQueueBufferRef) {
        if ending { return }
        let data = buffer.pointee.mAudioData
        memset(data, 0, 1920)
        var used = 0
        if let byte = pending {
            data.storeBytes(of: byte, as: UInt8.self)
            pending = nil
            used = 1
        }
        while used < 960 {
            let n = read(STDIN_FILENO, data + used, 960-used)
            if n > 0 { used += n }
            else if n == 0 { ending = true; break }
            else if errno == EAGAIN { break }
            else if errno != EINTR { fail("stdin read failed") }
        }
        if used % 2 != 0 { pending = data.load(fromByteOffset: used-1, as: UInt8.self) }
        // Expand backwards so the stereo writes never overwrite unread samples.
        let samples = data.bindMemory(to: Int16.self, capacity: 960)
        for i in (0..<480).reversed() {
            let value: Int16 = i < used/2 ? samples[i] : 0
            samples[2*i] = value
            samples[2*i+1] = value
        }
        buffer.pointee.mAudioDataByteSize = 1920
        check(AudioQueueEnqueueBuffer(queue, buffer, 0, nil), "play")
        if ending {
            DispatchQueue.global().asyncAfter(deadline: .now() + 0.15) {
                if pending != nil { fail("Incomplete PCM sample") }
                exit(0)
            }
        }
    }

    static func main() {
        let options = Options(input: false)
        let name = options.name ?? "BlackHole 2ch"
        if let seconds = options.number {
            record(uid: device(name, input: true), seconds: seconds)
        }
        let uid = device(name, input: false)
        guard fcntl(0, F_SETFL, fcntl(0, F_GETFL) | O_NONBLOCK) != -1 else { fail("stdin flags") }
        var stream = format(2)
        var queue: AudioQueueRef?
        check(AudioQueueNewOutput(&stream, { _, q, b in Sink.fill(q, b) },
                                  nil, nil, nil, 0, &queue), "create output")
        start(queue, uid: uid, input: false)
    }
}
