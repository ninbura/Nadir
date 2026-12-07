import Darwin
import Foundation

// Parse lightweight CLI flags:
//   --frame-socket <path>     Unix socket opened by nadir-app for preview frames
//   --extension-id <bundleId> CMIO system extension bundle identifier
//   --probe                   Print discovered devices & extension status as JSON and exit
var frameSocketPath: String?
var extensionId = "com.ninbura.nadir.camera-extension"
var probeOnly = false

var idx = 1
let args = CommandLine.arguments
while idx < args.count {
    switch args[idx] {
    case "--frame-socket":
        if idx + 1 < args.count {
            frameSocketPath = args[idx + 1]
            idx += 2
        } else {
            idx += 1
        }
    case "--extension-id":
        if idx + 1 < args.count {
            extensionId = args[idx + 1]
            idx += 2
        } else {
            idx += 1
        }
    case "--probe":
        probeOnly = true
        idx += 1
    default:
        idx += 1
    }
}

// Derive extension bundle ID from enclosing app bundle when not explicitly passed.
if !args.contains("--extension-id"), let appBundleID = Bundle.main.bundleIdentifier {
    extensionId = "\(appBundleID).camera-extension"
}

let writer = EventWriter()
let previewSocket = PreviewSocketClient(socketPath: frameSocketPath)
let sinkManager = CMIOSinkManager()
let engine = CaptureEngine(writer: writer, previewSocket: previewSocket, sinkManager: sinkManager)
let extensionController = ExtensionController(
    extensionIdentifier: extensionId,
    writer: writer,
    sinkManager: sinkManager
)

if probeOnly {
    writer.send(DevicesEvent(devices: engine.enumerateDevices()))
    extensionController.emitCurrentStatus()
    exit(0)
}

func parseRes(_ pair: [Int]?) -> (Int, Int)? {
    guard let p = pair, p.count == 2, p[0] > 0, p[1] > 0 else { return nil }
    return (p[0], p[1])
}

// Read newline-delimited JSON commands from stdin on a dedicated thread so the main RunLoop
// stays free for OSSystemExtensionManager delegate callbacks and AppKit/CoreMediaIO events.
let stdinThread = Thread {
    let decoder = JSONDecoder()
    while let line = readLine(strippingNewline: true) {
        let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { continue }
        guard let data = trimmed.data(using: .utf8),
            let command = try? decoder.decode(HelperCommand.self, from: data)
        else { continue }

        switch command.cmd {
        case "list_devices":
            writer.send(DevicesEvent(devices: engine.enumerateDevices()))
        case "start":
            engine.start(
                deviceName: command.device,
                captureResolution: parseRes(command.captureResolution),
                captureFps: command.captureFps,
                lockConfig: command.lockConfig ?? false,
                previewEnabled: command.previewEnabled ?? true,
                previewResolution: parseRes(command.previewResolution),
                virtualCameras: command.virtualCameras ?? []
            )
        case "update_outputs":
            let resUpdate: (Int, Int)??
            if command.clearPreviewResolution == true {
                resUpdate = .some(nil)
            } else if let res = command.previewResolution {
                resUpdate = .some(parseRes(res))
            } else {
                resUpdate = nil
            }
            engine.updateOutputs(
                previewEnabled: command.previewEnabled,
                previewResolution: resUpdate,
                virtualCameras: command.virtualCameras
            )
        case "sync_virtual_cameras":
            if let roster = command.roster {
                _ = sinkManager.syncRoster(roster)
            }
            extensionController.emitCurrentStatus()
        case "set_lock_config":
            engine.setLockConfig(command.lockConfig ?? false)
        case "stop":
            engine.stop()
        case "extension_status":
            extensionController.emitCurrentStatus()
        case "install_extension":
            extensionController.activate()
        case "uninstall_extension":
            extensionController.deactivate()
        case "shutdown":
            extensionController.shutdown()
            engine.stop()
            previewSocket.closeSocket()
            exit(0)
        default:
            break
        }
    }
    // Parent closed stdin — shut down cleanly and release any camera lock.
    extensionController.shutdown()
    engine.stop()
    previewSocket.closeSocket()
    exit(0)
}
stdinThread.name = "nadir-mac-capture-stdin"
stdinThread.start()

signal(SIGTERM, SIG_IGN)
signal(SIGINT, SIG_IGN)
let sigTermSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .global(qos: .userInitiated))
sigTermSource.setEventHandler {
    extensionController.shutdown()
    engine.stop()
    previewSocket.closeSocket()
    exit(0)
}
sigTermSource.resume()
let sigIntSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: .global(qos: .userInitiated))
sigIntSource.setEventHandler {
    extensionController.shutdown()
    engine.stop()
    previewSocket.closeSocket()
    exit(0)
}
sigIntSource.resume()

// Emit initial extension status once ready.
extensionController.emitCurrentStatus()
RunLoop.main.run()
