import Network
import UIKit
import UserNotifications
import WebKit

/// Answers the calls Rust makes on iOS and iPadOS: picking files, sharing them, notifications,
/// background time and the pairing camera. The web view has no way in here; it asks Rust.
///
/// A call is `{"id", "method", "params"}` and is answered once with `{"id", "result"}` or
/// `{"id", "error", "errorCode"}`. `{"event", …}` tells Rust something it did not ask for.
final class LegionNativeBridge: NSObject {
  static let shared = LegionNativeBridge()

  typealias Receive = @convention(c) (UnsafePointer<CChar>?) -> Void

  /// One call from Rust, to be answered exactly once from any thread.
  struct Call {
    let id: UInt64
    let params: [String: Any]

    func text(_ key: String) -> String { params[key] as? String ?? "" }

    func succeed(_ result: [String: Any] = [:]) {
      LegionNativeBridge.shared.tell(["id": id, "result": result])
    }

    func fail(_ code: String, _ message: String) {
      LegionNativeBridge.shared.tell(["id": id, "error": message, "errorCode": code])
    }
  }

  private var receive: Receive?
  private let webViews = NSHashTable<WKWebView>.weakObjects()
  private let network = NWPathMonitor()
  private var textSizeWatched = false
  private var contentSize: NSKeyValueObservation?

  func install(_ receive: @escaping Receive) {
    self.receive = receive
    LegionNotifications.shared.install()
    // For "large transfers on Wi-Fi only": cellular and personal hotspots count as expensive.
    network.pathUpdateHandler = { path in
      self.tell(["event": "network_changed", "unmetered": !path.isExpensive])
    }
  }

  func handle(_ message: String) {
    guard let data = message.data(using: .utf8),
          let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
          let id = (body["id"] as? NSNumber)?.uint64Value,
          let method = body["method"] as? String else {
      return
    }
    let call = Call(id: id, params: body["params"] as? [String: Any] ?? [:])
    // Rust asks for background time from the main thread while the app is leaving the screen, and
    // the next turn of the run loop can come too late.
    if Thread.isMainThread {
      run(method, call)
    } else {
      DispatchQueue.main.async { self.run(method, call) }
    }
  }

  private func run(_ method: String, _ call: Call) {
    switch method {
    case "deviceInfo":
      // Rust listens from here on, so the first report is not lost.
      if network.queue == nil {
        network.start(queue: DispatchQueue(label: "legion.network"))
      }
      call.succeed([
        "tablet": UIDevice.current.userInterfaceIdiom == .pad,
        "name": UIDevice.current.name,
      ])
    case "pickUploadFiles": LegionFilePicker.shared.pick(call)
    case "shareFile": LegionFiles.share(call)
    case "showInFolder": LegionFiles.showInFolder(call)
    case "takePendingShare": LegionShareInbox.shared.take(call)
    case "requestNotifications": LegionNotifications.shared.request(call)
    case "notificationsEnabled": LegionNotifications.shared.enabled(call)
    case "notify": LegionNotifications.shared.notify(call)
    case "withdrawNotice": LegionNotifications.shared.withdraw(call)
    case "beginBackground": LegionBackgroundTime.shared.begin(call)
    case "endBackground": LegionBackgroundTime.shared.end(call)
    case "scanCode": LegionScannerController.scan(call)
    default: call.fail("unsupported", "This version of Legion cannot do that on this device.")
    }
  }

  func tell(_ message: [String: Any]) {
    guard let receive = receive,
          let data = try? JSONSerialization.data(withJSONObject: message),
          let text = String(data: data, encoding: .utf8) else {
      return
    }
    text.withCString { receive($0) }
  }

  /// The view controller a sheet can be presented from, or nil when one is already up.
  static func presenter() -> UIViewController? {
    let windows = UIApplication.shared.connectedScenes
      .compactMap { $0 as? UIWindowScene }
      .flatMap { $0.windows }
    let root = (windows.first { $0.isKeyWindow } ?? windows.first)?.rootViewController
    return root?.presentedViewController == nil ? root : nil
  }

  /// Presents `sheet`, which on an iPad hangs in the middle of the window's lower edge.
  static func present(_ sheet: UIViewController, over presenter: UIViewController) {
    if let popover = sheet.popoverPresentationController {
      let bounds = presenter.view.bounds
      popover.sourceView = presenter.view
      popover.sourceRect = CGRect(x: bounds.midX, y: bounds.maxY - 1, width: 1, height: 1)
      popover.permittedArrowDirections = []
    }
    presenter.present(sheet, animated: true)
  }

  // MARK: - The page

  /// Lets the page's text follow the text size chosen in Settings, as it does on Android.
  func attach(to webView: WKWebView) {
    webViews.add(webView)
    webView.configuration.userContentController.addUserScript(
      WKUserScript(source: textSizeScript(), injectionTime: .atDocumentStart, forMainFrameOnly: true)
    )
    // The page reaches under the home indicator, which WebKit learns from the page but takes up
    // only when the view is laid out again. Until then a strip below the page stays empty.
    contentSize = webView.scrollView.observe(\.contentSize) { [weak webView] scrollView, _ in
      if scrollView.contentSize.height < scrollView.bounds.height {
        webView?.setNeedsLayout()
      }
    }
    if !textSizeWatched {
      textSizeWatched = true
      NotificationCenter.default.addObserver(
        self,
        selector: #selector(textSizeChanged),
        name: UIContentSizeCategory.didChangeNotification,
        object: nil
      )
    }
  }

  /// Runs `name` as an event of the page's window.
  func dispatch(_ name: String, detail: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: detail),
          let json = String(data: data, encoding: .utf8) else {
      return
    }
    evaluate("window.dispatchEvent(new CustomEvent('\(name)', { detail: \(json) }))")
  }

  private func evaluate(_ script: String) {
    for webView in webViews.allObjects {
      webView.evaluateJavaScript(script, completionHandler: nil)
    }
  }

  /// Text grows to twice its size, which is also where Android stops.
  private func textSizeScript() -> String {
    let scale = UIFontMetrics(forTextStyle: .body).scaledValue(for: 100) / 100
    let percent = Int((min(max(scale, 0.8), 2) * 100).rounded())
    return "document.documentElement.style.webkitTextSizeAdjust = '\(percent)%'"
  }

  @objc private func textSizeChanged() {
    evaluate(textSizeScript())
  }
}

/// Gives transfers the time iOS grants an app that leaves the screen. Rust pauses them when it
/// runs out, so the queue is saved before the app is suspended.
final class LegionBackgroundTime {
  static let shared = LegionBackgroundTime()

  private var task = UIBackgroundTaskIdentifier.invalid

  func begin(_ call: LegionNativeBridge.Call) {
    if task == .invalid {
      task = UIApplication.shared.beginBackgroundTask(withName: "Legion transfers") { [weak self] in
        LegionNativeBridge.shared.tell(["event": "background_expired"])
        self?.finish()
      }
    }
    if task == .invalid {
      LegionNativeBridge.shared.tell(["event": "background_expired"])
    }
    call.succeed()
  }

  func end(_ call: LegionNativeBridge.Call) {
    finish()
    call.succeed()
  }

  private func finish() {
    guard task != .invalid else { return }
    let ended = task
    task = .invalid
    UIApplication.shared.endBackgroundTask(ended)
  }
}

/// Posts what became of transfers while Legion was not on screen. iOS shows none of it while
/// Legion is in front, where the page says it already.
final class LegionNotifications: NSObject, UNUserNotificationCenterDelegate {
  static let shared = LegionNotifications()

  private static let retryCategory = "legion.retry"
  private static let retryAction = "retry_batch"

  /// Where a tap on a notification leads, until the page is there to follow it.
  private var pendingFolder: [String: Any]?
  private var pageListens = false

  func install() {
    let center = UNUserNotificationCenter.current()
    center.delegate = self
    center.setNotificationCategories([
      UNNotificationCategory(
        identifier: Self.retryCategory,
        actions: [
          UNNotificationAction(identifier: Self.retryAction, title: "Try again", options: [.foreground])
        ],
        intentIdentifiers: []
      )
    ])
  }

  func request(_ call: LegionNativeBridge.Call) {
    UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, _ in
      call.succeed(["enabled": granted])
    }
  }

  func enabled(_ call: LegionNativeBridge.Call) {
    UNUserNotificationCenter.current().getNotificationSettings { settings in
      let allowed = settings.authorizationStatus == .authorized
        || settings.authorizationStatus == .provisional
      call.succeed(["enabled": allowed])
    }
  }

  func notify(_ call: LegionNativeBridge.Call) {
    let content = UNMutableNotificationContent()
    content.title = call.text("title")
    content.body = call.text("text")
    if (call.params["openFolder"] as? Bool) == true {
      content.userInfo = ["machine": call.text("machine"), "dir": call.text("dir")]
    } else if (call.params["retry"] as? Bool) == true {
      content.categoryIdentifier = Self.retryCategory
      content.userInfo = ["batch": call.text("batch")]
    }
    UNUserNotificationCenter.current().add(
      UNNotificationRequest(identifier: call.text("tag"), content: content, trigger: nil)
    )
    call.succeed()
  }

  /// Takes a notification away that no longer says what is so.
  func withdraw(_ call: LegionNativeBridge.Call) {
    UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: [call.text("tag")])
    call.succeed()
  }

  /// The page is up and listens, so a tap that started Legion can lead where it points.
  func pageIsListening() {
    pageListens = true
    if let folder = pendingFolder {
      pendingFolder = nil
      LegionNativeBridge.shared.dispatch("legion:open-files", detail: folder)
    }
  }

  func userNotificationCenter(
    _ center: UNUserNotificationCenter,
    didReceive response: UNNotificationResponse,
    withCompletionHandler completionHandler: @escaping () -> Void
  ) {
    let info = response.notification.request.content.userInfo
    if response.actionIdentifier == Self.retryAction, let batch = info["batch"] as? String {
      LegionNativeBridge.shared.tell([
        "event": "notification_action", "action": Self.retryAction, "batch": batch,
      ])
    } else if response.actionIdentifier == UNNotificationDefaultActionIdentifier,
              let machine = info["machine"] as? String, let dir = info["dir"] as? String {
      pendingFolder = ["machine": machine, "dir": dir]
      if pageListens {
        pageIsListening()
      }
    }
    completionHandler()
  }
}

@_cdecl("legion_install_ios_native_bridge")
public func legionInstallIosNativeBridge(
  _ receive: @escaping @convention(c) (UnsafePointer<CChar>?) -> Void
) {
  LegionNativeBridge.shared.install(receive)
}

@_cdecl("legion_ios_native_handle")
public func legionIosNativeHandle(_ message: UnsafePointer<CChar>?) {
  guard let message = message else { return }
  LegionNativeBridge.shared.handle(String(cString: message))
}

@_cdecl("legion_ios_native_attach_webview")
public func legionIosNativeAttachWebview(_ webviewPtr: UnsafeMutableRawPointer?) {
  guard let webviewPtr = webviewPtr else { return }
  let webView = Unmanaged<WKWebView>.fromOpaque(webviewPtr).takeUnretainedValue()
  LegionNativeBridge.shared.attach(to: webView)
}
