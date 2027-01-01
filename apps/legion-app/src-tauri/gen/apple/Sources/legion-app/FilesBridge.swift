import PhotosUI
import UIKit
import UniformTypeIdentifiers

/// Hands files out of Legion: to other apps through the share sheet, and to the Files app.
enum LegionFiles {
  static func share(_ call: LegionNativeBridge.Call) {
    let url = URL(fileURLWithPath: call.text("path"))
    guard FileManager.default.fileExists(atPath: url.path) else {
      call.fail("not_found", "This file is no longer on this device.")
      return
    }
    guard UIApplication.shared.applicationState != .background,
          let presenter = LegionNativeBridge.presenter() else {
      call.fail("failed", "Open the file again when Legion is in front.")
      return
    }
    let sheet = UIActivityViewController(activityItems: [url], applicationActivities: nil)
    LegionNativeBridge.present(sheet, over: presenter)
    call.succeed()
  }

  static func showInFolder(_ call: LegionNativeBridge.Call) {
    let path = call.text("path")
    guard FileManager.default.fileExists(atPath: path) else {
      call.fail("not_found", "This file is no longer on this device.")
      return
    }
    var address = URLComponents()
    address.scheme = "shareddocuments"
    address.host = ""
    address.path = path
    guard let url = address.url else {
      call.fail("failed", "The Files app could not be opened.")
      return
    }
    UIApplication.shared.open(url, options: [:]) { opened in
      if opened {
        call.succeed()
      } else {
        call.fail("failed", "The Files app could not be opened.")
      }
    }
  }

  /// Puts `source` into a folder of its own below `dir`, so that equal names never meet.
  static func stage(_ source: URL, in dir: URL, move: Bool) throws -> [String: Any] {
    let files = FileManager.default
    var isFolder: ObjCBool = false
    guard files.fileExists(atPath: source.path, isDirectory: &isFolder), !isFolder.boolValue else {
      throw CocoaError(.fileReadUnsupportedScheme)
    }
    try files.createDirectory(at: dir, withIntermediateDirectories: true)
    let target = dir.appendingPathComponent(source.lastPathComponent)
    if move {
      try files.moveItem(at: source, to: target)
    } else {
      try files.copyItem(at: source, to: target)
    }
    let size = try target.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
    return ["path": target.path, "name": target.lastPathComponent, "size": size]
  }
}

/// Picks files to upload, from the photo library or the Files app. What is picked is copied into
/// the folder Rust names, because iOS takes back access to the original. Reading a photo can outlast
/// its sheet, so every answer names the call it is for, and comes to nothing once that has one.
final class LegionFilePicker: NSObject, PHPickerViewControllerDelegate, UIDocumentPickerDelegate,
  UIAdaptivePresentationControllerDelegate
{
  static let shared = LegionFilePicker()

  private var call: LegionNativeBridge.Call?

  func pick(_ call: LegionNativeBridge.Call) {
    guard self.call == nil, let presenter = LegionNativeBridge.presenter() else {
      call.fail("failed", "Another sheet is already open.")
      return
    }
    self.call = call
    let menu = UIAlertController(title: nil, message: nil, preferredStyle: .actionSheet)
    menu.addAction(UIAlertAction(title: "Photo Library", style: .default) { _ in
      var photos = PHPickerConfiguration()
      photos.selectionLimit = 0
      // The file as it is, not one made for older devices.
      photos.preferredAssetRepresentationMode = .current
      let picker = PHPickerViewController(configuration: photos)
      picker.delegate = self
      self.show(picker, over: presenter)
    })
    menu.addAction(UIAlertAction(title: "Files", style: .default) { _ in
      let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.data], asCopy: true)
      picker.allowsMultipleSelection = true
      picker.delegate = self
      self.show(picker, over: presenter)
    })
    // On an iPad a tap beside the menu cancels too, and runs this.
    menu.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in self.answer(call, []) })
    LegionNativeBridge.present(menu, over: presenter)
  }

  private func show(_ picker: UIViewController, over presenter: UIViewController) {
    picker.presentationController?.delegate = self
    presenter.present(picker, animated: true)
  }

  private func answer(
    _ call: LegionNativeBridge.Call?, _ files: [[String: Any]], failed: Int = 0
  ) {
    guard let call = call, call.id == self.call?.id else {
      remove(files)
      return
    }
    self.call = nil
    if files.isEmpty && failed > 0 {
      call.fail("failed", failed == 1 ? "This file could not be read." : "These files could not be read.")
    } else {
      call.succeed(["files": files])
    }
  }

  /// Removes copies nobody takes. Each has a folder of its own.
  private func remove(_ files: [[String: Any]]) {
    for path in files.compactMap({ $0["path"] as? String }) {
      try? FileManager.default.removeItem(at: URL(fileURLWithPath: path).deletingLastPathComponent())
    }
  }

  /// Answers with what could be read. When something could not, the person decides first whether the
  /// rest goes out without it.
  private func deliver(
    _ call: LegionNativeBridge.Call?, _ files: [[String: Any]], failed: Int
  ) {
    guard let call = call, call.id == self.call?.id, failed > 0, !files.isEmpty else {
      answer(call, files, failed: failed)
      return
    }
    guard let presenter = LegionNativeBridge.presenter() else {
      // The picker is still leaving the screen.
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { self.deliver(call, files, failed: failed) }
      return
    }
    let question = UIAlertController(
      title: failed == 1 ? "1 file could not be read" : "\(failed) files could not be read",
      message: nil,
      preferredStyle: .alert
    )
    question.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in
      self.remove(files)
      self.answer(call, [])
    })
    let send = UIAlertAction(title: "Send the rest", style: .default) { _ in self.answer(call, files) }
    question.addAction(send)
    question.preferredAction = send
    presenter.present(question, animated: true)
  }

  private func newFolder() -> URL {
    URL(fileURLWithPath: call?.text("dir") ?? NSTemporaryDirectory())
      .appendingPathComponent(UUID().uuidString)
  }

  func presentationControllerDidDismiss(_ presentationController: UIPresentationController) {
    answer(call, [])
  }

  func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
    answer(call, [])
  }

  func documentPicker(
    _ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]
  ) {
    // These are already copies of Legion's own, so moving them costs nothing.
    let files = urls.compactMap { try? LegionFiles.stage($0, in: newFolder(), move: true) }
    deliver(call, files, failed: urls.count - files.count)
  }

  func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
    guard !results.isEmpty else {
      picker.dismiss(animated: true)
      answer(call, [])
      return
    }
    let call = self.call
    // A photo can still have to come from iCloud, so the library stays up and says it is busy.
    let busy = UIActivityIndicatorView(style: .large)
    busy.frame = picker.view.bounds
    busy.autoresizingMask = [.flexibleWidth, .flexibleHeight]
    busy.backgroundColor = UIColor.systemBackground.withAlphaComponent(0.6)
    busy.startAnimating()
    picker.view.addSubview(busy)

    var files = [[String: Any]?](repeating: nil, count: results.count)
    let lock = NSLock()
    let group = DispatchGroup()
    for (index, result) in results.enumerated() {
      let provider = result.itemProvider
      let types = provider.registeredTypeIdentifiers
      let type = types.first { UTType($0)?.conforms(to: .movie) == true }
        ?? types.first { UTType($0)?.conforms(to: .image) == true }
        ?? UTType.data.identifier
      let folder = newFolder()
      group.enter()
      provider.loadFileRepresentation(forTypeIdentifier: type) { url, _ in
        // The file is gone when this returns.
        let staged = url.flatMap { try? LegionFiles.stage($0, in: folder, move: false) }
        lock.lock()
        files[index] = staged
        lock.unlock()
        group.leave()
      }
    }
    group.notify(queue: .main) {
      picker.dismiss(animated: true)
      let read = files.compactMap { $0 }
      self.deliver(call, read, failed: files.count - read.count)
    }
  }
}

/// Takes files other apps open in Legion from their share sheet. iOS lends each file for a moment,
/// so it is copied at once and waits here until the page asks for it.
final class LegionShareInbox {
  static let shared = LegionShareInbox()

  private static let maxItems = 500
  /// Copying and handing over happen in order, so whoever asks waits for a share being read.
  private let queue = DispatchQueue(label: "legion.share-inbox")
  private var pending: (folder: URL, share: [String: Any])?

  func receive(_ contexts: Set<UIOpenURLContext>) {
    let files = contexts
      .filter { $0.url.isFileURL }
      .map { (url: $0.url, inPlace: $0.options.openInPlace) }
      .sorted { $0.url.lastPathComponent.localizedStandardCompare($1.url.lastPathComponent) == .orderedAscending }
    guard !files.isEmpty else { return }
    let borrowed = files.map { $0.url.startAccessingSecurityScopedResource() }
    queue.async {
      let id = UUID().uuidString.lowercased()
      let folder = FileManager.default.temporaryDirectory.appendingPathComponent("share-\(id)")
      var items: [[String: Any]] = []
      var skipped = 0
      for (n, file) in files.prefix(Self.maxItems).enumerated() {
        var staged: [String: Any]?
        NSFileCoordinator().coordinate(readingItemAt: file.url, options: [], error: nil) { url in
          staged = try? LegionFiles.stage(
            url, in: folder.appendingPathComponent(String(n)), move: !file.inPlace
          )
        }
        if let staged = staged {
          items.append(["n": n, "name": staged["name"] ?? "", "size": staged["size"] ?? 0])
        } else {
          skipped += 1
        }
      }
      for (file, started) in zip(files, borrowed) where started {
        file.url.stopAccessingSecurityScopedResource()
      }
      if let older = self.pending {
        try? FileManager.default.removeItem(at: older.folder)
      }
      self.pending = (folder, [
        "shareId": id,
        "kind": "files",
        "skipped": skipped,
        "truncated": files.count > Self.maxItems,
        "items": items,
      ])
      LegionNativeBridge.shared.tell(["event": "share_received"])
    }
  }

  /// Moves the waiting share into the folder Rust names, under its id.
  func take(_ call: LegionNativeBridge.Call) {
    LegionNotifications.shared.pageIsListening()
    queue.async {
      guard let (folder, share) = self.pending, let id = share["shareId"] as? String else {
        call.succeed()
        return
      }
      self.pending = nil
      let files = FileManager.default
      let dir = URL(fileURLWithPath: call.text("dir"))
      do {
        try files.createDirectory(at: dir, withIntermediateDirectories: true)
        if files.fileExists(atPath: folder.path) {
          try files.moveItem(at: folder, to: dir.appendingPathComponent(id))
        }
        call.succeed(["share": share])
      } catch {
        try? files.removeItem(at: folder)
        call.fail("failed", "The shared files could not be kept: \(error.localizedDescription)")
      }
    }
  }
}

@_cdecl("legion_ios_open_url_contexts")
public func legionIosOpenUrlContexts(_ contextsPtr: UnsafeMutableRawPointer?) {
  guard let contextsPtr = contextsPtr else { return }
  let contexts = Unmanaged<NSSet>.fromOpaque(contextsPtr).takeUnretainedValue()
  LegionShareInbox.shared.receive(contexts as? Set<UIOpenURLContext> ?? [])
}
