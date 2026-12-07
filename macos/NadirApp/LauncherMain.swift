import Darwin
import Foundation
import SystemExtensions

// Main CFBundleExecutable for Nadir.app:
// - Normal launch: immediately `execv`s the sibling Rust GPUI binary (`nadir-bin`) in place
//   (same PID, same single Dock icon, same Nadir.app TCC identity).
// - Extension lifecycle (`--activate-extension` / `--deactivate-extension`): runs inside
//   CFBundleExecutable so `OSSystemExtensionManager` sees Nadir.app's provisioning profile
//   and `com.apple.developer.system-extension.install` entitlement cleanly.

private struct LauncherExtensionEvent: Encodable {
    let event = "extension_status"
    let state: String
    let message: String
    let registeredDeviceCount: Int
}

private func emitJSON(_ ev: LauncherExtensionEvent) {
    guard let data = try? JSONEncoder().encode(ev) else { return }
    var line = data
    line.append(0x0A)
    line.withUnsafeBytes { raw in
        guard let base = raw.baseAddress else { return }
        _ = Darwin.write(STDOUT_FILENO, base, raw.count)
    }
}

private final class LauncherExtensionDelegate: NSObject, OSSystemExtensionRequestDelegate, @unchecked Sendable {
    private let isActivation: Bool

    init(isActivation: Bool) {
        self.isActivation = isActivation
        super.init()
    }

    func request(
        _ request: OSSystemExtensionRequest,
        actionForReplacingExtension existing: OSSystemExtensionProperties,
        withExtension ext: OSSystemExtensionProperties
    ) -> OSSystemExtensionRequest.ReplacementAction {
        .replace
    }

    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        emitJSON(
            LauncherExtensionEvent(
                state: "needs_approval",
                message: "Approve Nadir in System Settings > General > Login Items & Extensions > Camera Extensions",
                registeredDeviceCount: 0
            )
        )
    }

    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {
        switch result {
        case .completed:
            if isActivation {
                emitJSON(
                    LauncherExtensionEvent(
                        state: "active",
                        message: "Virtual camera extension activated",
                        registeredDeviceCount: 1
                    )
                )
            } else {
                emitJSON(
                    LauncherExtensionEvent(
                        state: "not_installed",
                        message: "Virtual camera extension deactivated",
                        registeredDeviceCount: 0
                    )
                )
            }
        case .willCompleteAfterReboot:
            emitJSON(
                LauncherExtensionEvent(
                    state: "needs_approval",
                    message: isActivation
                        ? "Virtual camera extension update will complete after reboot"
                        : "Virtual camera extension removal will complete after reboot",
                    registeredDeviceCount: 0
                )
            )
        @unknown default:
            emitJSON(
                LauncherExtensionEvent(
                    state: isActivation ? "active" : "not_installed",
                    message: "Virtual camera extension request completed",
                    registeredDeviceCount: isActivation ? 1 : 0
                )
            )
        }
        exit(0)
    }

    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) {
        let nsErr = error as NSError
        let msg: String
        switch nsErr.code {
        case OSSystemExtensionError.unsupportedParentBundleLocation.rawValue:
            msg = "Move Nadir.app to /Applications before activating the virtual camera extension"
        case OSSystemExtensionError.missingEntitlement.rawValue:
            msg = "Missing system-extension entitlement — build and sign Nadir.app with your Apple Developer team"
        default:
            msg = "Extension error (\(nsErr.code)): \(error.localizedDescription)"
        }
        emitJSON(
            LauncherExtensionEvent(
                state: "error",
                message: msg,
                registeredDeviceCount: 0
            )
        )
        exit(1)
    }
}

@main
enum NadirLauncher {
    static func main() {
        let args = CommandLine.arguments
        if args.count >= 2 && (args[1] == "--activate-extension" || args[1] == "--deactivate-extension") {
            let isActivation = (args[1] == "--activate-extension")
            let defaultExtId = Bundle.main.bundleIdentifier.map { "\($0).camera-extension" }
                ?? "com.ninbura.nadir.camera-extension"
            let extId = args.count >= 3 ? args[2] : defaultExtId
            let delegate = LauncherExtensionDelegate(isActivation: isActivation)
            let req: OSSystemExtensionRequest = isActivation
                ? OSSystemExtensionRequest.activationRequest(forExtensionWithIdentifier: extId, queue: .main)
                : OSSystemExtensionRequest.deactivationRequest(forExtensionWithIdentifier: extId, queue: .main)
            req.delegate = delegate
            OSSystemExtensionManager.shared.submitRequest(req)

            // Guard against lingering forever if user ignores the System Settings approval prompt.
            DispatchQueue.main.asyncAfter(deadline: .now() + 180) {
                exit(0)
            }
            withExtendedLifetime(delegate) {
                RunLoop.main.run()
            }
            exit(0)
        }

        // Normal launch: execv sibling `nadir-bin` in place.
        let exeURL = URL(fileURLWithPath: CommandLine.arguments[0]).resolvingSymlinksInPath()
        let rustBinPath = exeURL.deletingLastPathComponent().appendingPathComponent("nadir-bin").path

        var cArgs: [UnsafeMutablePointer<CChar>?] = [strdup(rustBinPath)]
        for arg in CommandLine.arguments.dropFirst() {
            cArgs.append(strdup(arg))
        }
        cArgs.append(nil)

        execv(rustBinPath, &cArgs)
        let err = errno
        let msg = "Failed to launch \(rustBinPath): \(String(cString: strerror(err)))\n"
        _ = msg.withCString { Darwin.write(STDERR_FILENO, $0, strlen($0)) }
        exit(127)
    }
}
