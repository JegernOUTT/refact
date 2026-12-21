import CoreGraphics
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers

@testable import RefactKit

@Suite struct ComposerImagesTests {
  static func png(width: Int, height: Int, alpha: Bool) throws -> Data {
    let context = try #require(
      CGContext(
        data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpaceCreateDeviceRGB(),
        bitmapInfo: alpha ? CGImageAlphaInfo.premultipliedLast.rawValue : CGImageAlphaInfo.noneSkipLast.rawValue))
    context.setFillColor(CGColor(red: 0.2, green: 0.4, blue: 0.8, alpha: alpha ? 0.5 : 1))
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))
    let image = try #require(context.makeImage())
    let data = NSMutableData()
    let destination = try #require(CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil))
    CGImageDestinationAddImage(destination, image, nil)
    #expect(CGImageDestinationFinalize(destination))
    return data as Data
  }

  @Test func downsizesOpaqueImagesToJPEG() throws {
    let image = try ComposerImages.make(Self.png(width: 3000, height: 1000, alpha: false))
    #expect(image.dataURL.hasPrefix("data:image/jpeg;base64,"))
    #expect(max(image.width, image.height) == ComposerImages.maxDimension)
    #expect(image.thumbnail.map { max($0.width, $0.height) <= ComposerImages.thumbnailSize } == true)
  }

  @Test func keepsTransparencyAsPNG() throws {
    let image = try ComposerImages.make(Self.png(width: 64, height: 32, alpha: true))
    #expect(image.dataURL.hasPrefix("data:image/png;base64,"))
    #expect(image.width == 64 && image.height == 32)
  }

  @Test func rejectsUnreadableData() {
    #expect(throws: ComposerImageError.unreadable) { try ComposerImages.make(Data("not an image".utf8)) }
  }

  @Test func limitsCountPerMessage() throws {
    let image = try ComposerImages.make(Self.png(width: 8, height: 8, alpha: false))
    let full = (0..<ComposerImages.maxCount).map { _ in image }
    #expect(ComposerImages.admission(Array(full.dropLast()), adding: image) == nil)
    #expect(ComposerImages.admission(full, adding: image) != nil)
  }

  @MainActor @Test func controllerAttachesAndClearsSentImages() async throws {
    let controller = ComposerController(post: { _ in (202, .null) })
    let image = try ComposerImages.make(Self.png(width: 8, height: 8, alpha: false))
    controller.beginImport()
    #expect(!controller.canSend(text: "hi", contexts: 0), "wait for images being prepared")
    controller.finishImport(.success(image))
    var sent: [String] = []
    #expect(await controller.send("", contexts: []) { _, images, _ in sent = images })
    #expect(sent == [image.dataURL] && controller.images.isEmpty)
    controller.beginImport()
    controller.finishImport(.failure(ComposerImageError.tooLarge))
    #expect(controller.actionError == ComposerImageError.tooLarge.errorDescription)
  }
}
