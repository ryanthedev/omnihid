import Foundation
import AudioToolbox

// Six 10 ms frames. Only the reader thread waits for stdin.
final class JitterBuffer {
    private let lock = NSLock()
    private var frames = Array(repeating: [UInt8](repeating: 0, count: 960), count: 6)
    private var head = 0
    private var count = 0
    private var finished = false

    func push(_ frame: [UInt8]) {
        precondition(frame.count == 960)
        lock.lock()
        defer { lock.unlock() }
        frames[(head + count) % frames.count] = frame
        if count == frames.count {
            head = (head + 1) % frames.count
        } else {
            count += 1
        }
    }

    func finish() {
        lock.lock()
        finished = true
        lock.unlock()
    }

    // False only when EOF has been drained.
    func pull(into output: UnsafeMutableRawBufferPointer) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if count == 0 {
            output.initializeMemory(as: UInt8.self, repeating: 0)
            return !finished
        }
        frames[head].withUnsafeBytes { output.copyMemory(from: $0) }
        head = (head + 1) % frames.count
        count -= 1
        return true
    }
}

#if !TEST_JITTER
@main
struct Sink {
    static let ring = JitterBuffer()
    static var ending = false

    static func readFrames() {
        while true {
            var frame = [UInt8](repeating: 0, count: 960)
            var used = 0
            while used < 960 {
                let n = frame.withUnsafeMutableBytes {
                    read(STDIN_FILENO, $0.baseAddress?.advanced(by: used), 960 - used)
                }
                if n == 0 {
                    if used % 2 != 0 { fail("Incomplete PCM sample") }
                    if used > 0 { ring.push(frame) }
                    ring.finish()
                    return
                }
                if n < 0 {
                    if errno == EINTR { continue }
                    fail("stdin read failed")
                }
                used += n
            }
            ring.push(frame)
        }
    }

    static func fill(_ queue: AudioQueueRef, _ buffer: AudioQueueBufferRef) {
        if ending { return }
        let data = buffer.pointee.mAudioData
        ending = !ring.pull(into: UnsafeMutableRawBufferPointer(start: data, count: 960))
        // Expand backwards so the stereo writes never overwrite unread samples.
        let samples = data.bindMemory(to: Int16.self, capacity: 960)
        for i in (0..<480).reversed() {
            let value = samples[i]
            samples[2*i] = value
            samples[2*i+1] = value
        }
        buffer.pointee.mAudioDataByteSize = 1920
        check(AudioQueueEnqueueBuffer(queue, buffer, 0, nil), "play")
        if ending {
            DispatchQueue.global().asyncAfter(deadline: .now() + 0.15) {
                exit(0)
            }
        }
    }

    static func main() {
        let options = Options(input: false)
        let name = options.name ?? "BlackHole 2ch"
        if let seconds = options.number {
            // Include device lookup and the permission prompt in the deadline.
            DispatchQueue.global().asyncAfter(deadline: .now() + seconds + 3) {
                fail("Recording timed out without enough audio. Check input and macOS Microphone (TCC) permission")
            }
            record(uid: device(name, input: true), seconds: seconds)
        }
        let uid = device(name, input: false)
        DispatchQueue.global(qos: .userInitiated).async { readFrames() }
        var stream = format(2)
        var queue: AudioQueueRef?
        check(AudioQueueNewOutput(&stream, { _, q, b in Sink.fill(q, b) },
                                  nil, nil, nil, 0, &queue), "create output")
        start(queue, uid: uid, input: false)
    }
}
#endif
