import Foundation

@main
struct TestJitter {
    static func main() {
        let ring = JitterBuffer()
        var output = [UInt8](repeating: 255, count: 960)
        for i in 1...20 {
            ring.push([UInt8](repeating: UInt8(i), count: 960))
        }
        for i in 15...20 {
            precondition(output.withUnsafeMutableBytes { ring.pull(into: $0) })
            precondition(output == [UInt8](repeating: UInt8(i), count: 960))
        }
        precondition(output.withUnsafeMutableBytes { ring.pull(into: $0) })
        precondition(output.allSatisfy { $0 == 0 })
        ring.finish()
        precondition(!output.withUnsafeMutableBytes { ring.pull(into: $0) })
    }
}
