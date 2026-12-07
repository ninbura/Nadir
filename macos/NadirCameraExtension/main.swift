import CoreMediaIO
import Foundation
import os.log

let nadirExtensionLog = OSLog(subsystem: "com.ninbura.nadir.camera-extension", category: "extension")

let providerSource = NadirCameraProviderSource()
CMIOExtensionProvider.startService(provider: providerSource.provider)
CFRunLoopRun()
