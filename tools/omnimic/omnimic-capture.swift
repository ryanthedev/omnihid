import CoreAudio
import Foundation

@main
struct Capture {
    static func main() {
        let options = Options(input: true)
        if let hz = options.number {
            var phase = 0.0
            var deadline = DispatchTime.now().uptimeNanoseconds
            while true {
                let samples = (0..<480).map { _ -> Int16 in
                    defer { phase = (phase + hz/48000).truncatingRemainder(dividingBy: 1) }
                    return Int16(8192*sin(2 * Double.pi * phase)).littleEndian
                }
                samples.withUnsafeBytes { FileHandle.standardOutput.write(Data($0)) }
                deadline += 10_000_000
                let now = DispatchTime.now().uptimeNanoseconds
                if deadline > now { usleep(UInt32((deadline-now)/1000)) }
            }
        }
        if options.name == nil {
            var key = address(kAudioHardwarePropertyDefaultInputDevice)
            check(AudioObjectAddPropertyListenerBlock(systemID, &key, .global()) { _, _ in
                exit(0) // Router immediately reopens the new default input.
            }, "watch default microphone")
        }
        record(uid: device(options.name, input: true))
    }
}
