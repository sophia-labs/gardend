// swift shell/make-icon.swift --mark <1024-pixel square> <output icon.icns>   (the plant: one drawing at every size)
// swift shell/make-icon.swift --family <Shrubbery/design/engraving/impressions> <empty output>
// Optical masters are photographs from the Goo bench. Each is already a finished square.
// Keep the 16-pixel impression legible by cutting the feathers and hatching at the source.
import AppKit
import Foundation
import CoreGraphics
import ImageIO

let fs = FileManager.default
let space = CGColorSpace(name: CGColorSpace.sRGB)!
let args = CommandLine.arguments

func readPlate(_ url: URL) throws -> CGImage {
    guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
          let image = CGImageSourceCreateImageAtIndex(source, 0, nil), image.width == image.height
    else { throw CocoaError(.fileReadCorruptFile, userInfo: [NSFilePathErrorKey: url.path]) }
    return image
}

enum Mount { case dock, square, tile }

func mounted(_ image: CGImage, size: Int, mount: Mount) throws -> Data {
    let side = CGFloat(size)
    let inset = mount == .dock ? (side * (100 / 1024.0)).rounded() : 0
    let frame = CGRect(x: inset, y: inset + (mount == .dock ? (side * 10 / 1024).rounded() : 0),
                       width: side - 2*inset, height: side - 2*inset)
    let radius = mount == .square ? 0 : frame.width * (mount == .tile ? 0.208 : 0.225)
    let shape = CGPath(roundedRect: frame, cornerWidth: radius, cornerHeight: radius, transform: nil)
    let ctx = CGContext(data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0,
                        space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    ctx.interpolationQuality = .high
    if mount == .dock && size >= 32 {
        ctx.saveGState()
        ctx.setShadow(offset: CGSize(width: 0, height: -side * 10 / 1024), blur: side * 24 / 1024,
                      color: CGColor(gray: 0, alpha: 0.32))
        ctx.addPath(shape)
        ctx.setFillColor(CGColor(gray: 0, alpha: 1))
        ctx.fillPath()
        ctx.restoreGState()
    }
    ctx.addPath(shape)
    ctx.clip()
    ctx.draw(image, in: frame)
    return NSBitmapImageRep(cgImage: ctx.makeImage()!).representation(using: .png, properties: [:])!
}

func word(_ value: Int) -> [UInt8] {
    [UInt8(truncatingIfNeeded: value), UInt8(truncatingIfNeeded: value >> 8)]
}

func number(_ value: Int) -> [UInt8] { word(value) + word(value >> 16) }

// Each entry is a complete RGBA PNG. The byte value zero represents 256 pixels.
func ico(_ items: [(Int, Data)]) -> Data {
    var directory = Data([0, 0, 1, 0] + word(items.count))
    var images = Data()
    let start = 6 + 16 * items.count
    for (size, data) in items {
        precondition((1...256).contains(size))
        let dimension = UInt8(truncatingIfNeeded: size)
        directory += Data([dimension, dimension, 0, 0, 1, 0, 32, 0])
        directory += Data(number(data.count))
        directory += Data(number(start + images.count))
        images += data
    }
    return directory + images
}

func pack(_ set: URL, _ bundle: URL) throws {
    let tool = Process()
    tool.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
    tool.arguments = ["-c", "icns", "-o", bundle.path, set.path]
    try tool.run()
    tool.waitUntilExit()
    precondition(tool.terminationStatus == 0)
}

/// The Mac icon alone, from one square plate.
func mark(_ plate: URL, _ bundle: URL) throws {
    let image = try readPlate(plate)
    precondition(image.width == 1024, "the plate is 1024 pixels square")
    let set = fs.temporaryDirectory.appendingPathComponent("Sophia-\(UUID().uuidString).iconset")
    try fs.createDirectory(at: set, withIntermediateDirectories: true)
    defer { try? fs.removeItem(at: set) }
    for scale in [1, 2] {
        for size in [16, 32, 128, 256, 512] {
            let suffix = scale == 1 ? "" : "@2x"
            try mounted(image, size: size * scale, mount: .dock)
                .write(to: set.appendingPathComponent("icon_\(size)x\(size)\(suffix).png"))
        }
    }
    try pack(set, bundle)
}

func family(_ dir: URL, _ output: URL) throws {
    let masters = try [("pocket", 256), ("owl", 384), ("folio", 448), ("keystone", 1024)].map { name, px in
        let image = try readPlate(dir.appendingPathComponent(name + ".png"))
        precondition(image.width == px, "wrong plate size for \(name)")
        return image
    }
    func draw(_ size: Int, _ mount: Mount = .tile) throws -> Data {
        let effective = mount == .dock ? size * 824 / 1024 : size
        let plate = effective <= 24 ? 0 : effective <= 53 ? 1 : effective <= 116 ? 2 : 3
        return try mounted(masters[plate], size: size, mount: mount)
    }
    let set = output.appendingPathComponent("Sophia.iconset")
    let shell = output.appendingPathComponent("shell")
    let desktop = output.appendingPathComponent("desktop")
    let web = output.appendingPathComponent("web")
    try fs.createDirectory(at: output, withIntermediateDirectories: true)
    precondition(tryEmpty(output), "use a fresh destination")
    for url in [set, shell, desktop, web] {
        try fs.createDirectory(at: url, withIntermediateDirectories: false)
    }
    for scale in [1, 2] {
        for size in [16, 32, 128, 256, 512] {
            let suffix = scale == 1 ? "" : "@2x"
            try draw(size * scale, .dock).write(to: set.appendingPathComponent("icon_\(size)x\(size)\(suffix).png"))
        }
    }
    let bundle = output.appendingPathComponent("icon.icns")
    try pack(set, bundle)
    for d in [shell, desktop] {
        try fs.copyItem(at: bundle, to: d.appendingPathComponent("icon.icns"))
        for (size, name) in [(32, "32x32"), (128, "128x128"), (256, "128x128@2x"), (512, "icon")] {
            try draw(size).write(to: d.appendingPathComponent(name + ".png"))
        }
        let icons = try [16, 24, 32, 48, 64, 128, 256].map { ($0, try draw($0)) }
        try ico(icons).write(to: d.appendingPathComponent("icon.ico"))
    }
    for size in [30, 44, 71, 89, 107, 142, 150, 284, 310] {
        try draw(size).write(to: desktop.appendingPathComponent("Square\(size)x\(size)Logo.png"))
    }
    try draw(50).write(to: desktop.appendingPathComponent("StoreLogo.png"))
    for size in [16, 32, 48, 64, 128, 192, 512] {
        try draw(size).write(to: web.appendingPathComponent("sophia-\(size).png"))
    }
    try draw(180, .square).write(to: web.appendingPathComponent("apple-touch-icon.png"))
    try ico([16, 32, 48].map { ($0, try draw($0)) }).write(to: web.appendingPathComponent("favicon.ico"))
}

func tryEmpty(_ dir: URL) -> Bool {
    (try? fs.contentsOfDirectory(atPath: dir.path).isEmpty) == true
}

if args.count == 4 && args[1] == "--family" {
    try family(URL(fileURLWithPath: args[2]), URL(fileURLWithPath: args[3]))
} else if args.count == 4 && args[1] == "--mark" {
    try mark(URL(fileURLWithPath: args[2]), URL(fileURLWithPath: args[3]))
} else if args.count == 3 {
    // Original two-argument interface for a single 1024-pixel Mac master.
    let src = try readPlate(URL(fileURLWithPath: args[1]))
    try mounted(src, size: 1024, mount: .dock).write(to: URL(fileURLWithPath: args[2]))
} else {
    print("Use --family <impressions directory> <empty output directory> or <square input> <output PNG>")
    exit(2)
}
