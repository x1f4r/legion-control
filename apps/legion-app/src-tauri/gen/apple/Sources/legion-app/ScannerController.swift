import AVFoundation
import UIKit

/// The camera, full screen, until it sees a QR code or the person closes it.
final class LegionScannerController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
  private let call: LegionNativeBridge.Call
  private let session = AVCaptureSession()
  private let preview = AVCaptureVideoPreviewLayer()
  private let queue = DispatchQueue(label: "legion.scanner")
  private var answered = false

  static func scan(_ call: LegionNativeBridge.Call) {
    guard let camera = AVCaptureDevice.default(for: .video) else {
      call.fail("unsupported", "This device has no camera Legion can use.")
      return
    }
    AVCaptureDevice.requestAccess(for: .video) { granted in
      DispatchQueue.main.async {
        guard granted else {
          call.fail("denied", "Camera permission was not granted.")
          return
        }
        guard let presenter = LegionNativeBridge.presenter(),
              let scanner = LegionScannerController(call, camera: camera) else {
          call.fail("failed", "The camera could not be opened.")
          return
        }
        scanner.modalPresentationStyle = .fullScreen
        presenter.present(scanner, animated: true)
      }
    }
  }

  private init?(_ call: LegionNativeBridge.Call, camera: AVCaptureDevice) {
    self.call = call
    super.init(nibName: nil, bundle: nil)
    let codes = AVCaptureMetadataOutput()
    guard let input = try? AVCaptureDeviceInput(device: camera),
          session.canAddInput(input), session.canAddOutput(codes) else {
      return nil
    }
    session.addInput(input)
    session.addOutput(codes)
    guard codes.availableMetadataObjectTypes.contains(.qr) else { return nil }
    codes.metadataObjectTypes = [.qr]
    codes.setMetadataObjectsDelegate(self, queue: .main)
    // An iPad showing two apps side by side stops the camera without this.
    if #available(iOS 16.0, *), session.isMultitaskingCameraAccessSupported {
      session.isMultitaskingCameraAccessEnabled = true
    }
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError("LegionScannerController is made in code") }

  override var prefersStatusBarHidden: Bool { true }
  override var supportedInterfaceOrientations: UIInterfaceOrientationMask { .all }

  override func viewDidLoad() {
    super.viewDidLoad()
    view.backgroundColor = .black
    preview.session = session
    preview.videoGravity = .resizeAspectFill
    view.layer.addSublayer(preview)

    let hint = UILabel()
    hint.text = "Point the camera at the code on your computer"
    hint.font = .preferredFont(forTextStyle: .body)
    hint.adjustsFontForContentSizeCategory = true
    hint.textColor = .white
    hint.textAlignment = .center
    hint.numberOfLines = 0
    hint.layer.shadowOpacity = 0.8
    hint.layer.shadowRadius = 4
    hint.layer.shadowOffset = .zero

    var style = UIButton.Configuration.gray()
    style.title = "Cancel"
    style.cornerStyle = .capsule
    style.baseForegroundColor = .white
    style.contentInsets = NSDirectionalEdgeInsets(top: 12, leading: 24, bottom: 12, trailing: 24)
    let cancel = UIButton(
      configuration: style,
      primaryAction: UIAction { [weak self] _ in self?.finish(nil) }
    )

    let column = UIStackView(arrangedSubviews: [hint, cancel])
    column.axis = .vertical
    column.alignment = .center
    column.spacing = 20
    column.translatesAutoresizingMaskIntoConstraints = false
    view.addSubview(column)
    let safe = view.safeAreaLayoutGuide
    NSLayoutConstraint.activate([
      column.leadingAnchor.constraint(equalTo: safe.leadingAnchor, constant: 24),
      column.trailingAnchor.constraint(equalTo: safe.trailingAnchor, constant: -24),
      column.bottomAnchor.constraint(equalTo: safe.bottomAnchor, constant: -24),
    ])
  }

  override func viewDidLayoutSubviews() {
    super.viewDidLayoutSubviews()
    preview.frame = view.bounds
    guard let turn = view.window?.windowScene?.interfaceOrientation,
          let orientation = AVCaptureVideoOrientation(rawValue: turn.rawValue),
          let connection = preview.connection, connection.isVideoOrientationSupported else {
      return
    }
    connection.videoOrientation = orientation
  }

  override func viewWillAppear(_ animated: Bool) {
    super.viewWillAppear(animated)
    // Starting the camera blocks, which the main thread must not.
    queue.async { [session] in session.startRunning() }
  }

  override func viewDidDisappear(_ animated: Bool) {
    super.viewDidDisappear(animated)
    queue.async { [session] in session.stopRunning() }
    finish(nil)
  }

  override func accessibilityPerformEscape() -> Bool {
    finish(nil)
    return true
  }

  func metadataOutput(
    _ output: AVCaptureMetadataOutput,
    didOutput metadataObjects: [AVMetadataObject],
    from connection: AVCaptureConnection
  ) {
    let codes = metadataObjects.compactMap { ($0 as? AVMetadataMachineReadableCodeObject)?.stringValue }
    if let code = codes.first {
      finish(code)
    }
  }

  private func finish(_ code: String?) {
    guard !answered else { return }
    answered = true
    if let code = code {
      call.succeed(["content": code])
    } else {
      call.fail("cancelled", "QR code scan was cancelled.")
    }
    if !isBeingDismissed {
      presentingViewController?.dismiss(animated: true)
    }
  }
}
