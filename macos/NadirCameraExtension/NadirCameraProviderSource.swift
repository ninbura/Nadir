import CoreMediaIO
import Foundation
import os.log

final class NadirCameraProviderSource: NSObject, CMIOExtensionProviderSource, @unchecked Sendable {
    private(set) var provider: CMIOExtensionProvider!

    private let stateLock = NSLock()
    private var roster: [VirtualCameraDescriptor] = []
    private var deviceSources: [UUID: NadirCameraDeviceSource] = [:]
    private let mutationQueue = DispatchQueue(
        label: "com.ninbura.nadir.camera-extension.provider",
        qos: .userInitiated
    )

    override init() {
        super.init()
        provider = CMIOExtensionProvider(source: self, clientQueue: nil)

        let initial = NadirCameraRosterStore.load()
        roster = initial
        for desc in initial {
            do {
                let source = NadirCameraDeviceSource(descriptor: desc, providerSource: self)
                try provider.addDevice(source.device)
                deviceSources[desc.id] = source
                os_log(
                    .info, log: nadirExtensionLog,
                    "Registered virtual camera %{public}@ (%{public}@)",
                    desc.name, desc.id.uuidString
                )
            } catch {
                os_log(
                    .error, log: nadirExtensionLog,
                    "Failed to register initial virtual camera %{public}@: %{public}@",
                    desc.name, error.localizedDescription
                )
            }
        }
    }

    func currentRosterJSON() -> String {
        stateLock.lock()
        let copy = roster
        stateLock.unlock()
        return NadirCameraRosterStore.encodeJSON(copy)
    }

    func applyRosterJSON(_ json: String) {
        guard let data = json.data(using: .utf8),
            let decoded = try? JSONDecoder().decode([VirtualCameraDescriptor].self, from: data)
        else {
            os_log(.error, log: nadirExtensionLog, "Ignored invalid virtual camera roster JSON")
            return
        }
        let target = NadirCameraRosterStore.normalized(decoded)
        mutationQueue.async { [weak self] in
            self?.reconcileRoster(target)
        }
    }

    private func reconcileRoster(_ target: [VirtualCameraDescriptor]) {
        stateLock.lock()
        let current = roster
        let currentDevices = deviceSources
        stateLock.unlock()

        if current == target {
            return
        }

        let targetById = Dictionary(uniqueKeysWithValues: target.map { ($0.id, $0) })
        var updatedDevices = currentDevices

        // 1. Remove devices no longer present or whose immutable metadata (name / stream UUIDs) changed.
        // Only tear down a device AFTER `provider.removeDevice` succeeds so a failed removal never
        // leaves a dead device registered.
        for (id, source) in currentDevices {
            guard let desired = targetById[id] else {
                do {
                    try provider.removeDevice(source.device)
                    source.teardown()
                    updatedDevices.removeValue(forKey: id)
                    os_log(.info, log: nadirExtensionLog, "Removed virtual camera %{public}@", id.uuidString)
                } catch {
                    os_log(
                        .error, log: nadirExtensionLog,
                        "Failed to remove virtual camera %{public}@: %{public}@",
                        id.uuidString, error.localizedDescription
                    )
                }
                continue
            }
            if source.descriptor.requiresDeviceRecreation(comparedTo: desired) {
                do {
                    try provider.removeDevice(source.device)
                    source.teardown()
                    updatedDevices.removeValue(forKey: id)
                } catch {
                    os_log(
                        .error, log: nadirExtensionLog,
                        "Failed to remove virtual camera %{public}@ for update: %{public}@",
                        id.uuidString, error.localizedDescription
                    )
                }
            } else if source.descriptor.constantFps != desired.constantFps {
                source.setConstantFps(desired.constantFps)
            }
        }

        // 2. Add newly created or recreated devices.
        for desc in target where updatedDevices[desc.id] == nil {
            let source = NadirCameraDeviceSource(descriptor: desc, providerSource: self)
            do {
                try provider.addDevice(source.device)
                updatedDevices[desc.id] = source
                os_log(
                    .info, log: nadirExtensionLog,
                    "Added virtual camera %{public}@ (%{public}@)",
                    desc.name, desc.id.uuidString
                )
            } catch {
                os_log(
                    .error, log: nadirExtensionLog,
                    "Failed to add virtual camera %{public}@: %{public}@",
                    desc.name, error.localizedDescription
                )
            }
        }

        let activeRoster = target.filter { updatedDevices[$0.id] != nil }
        stateLock.lock()
        roster = activeRoster
        deviceSources = updatedDevices
        stateLock.unlock()
        NadirCameraRosterStore.save(activeRoster)
    }

    // MARK: - CMIOExtensionProviderSource

    func connect(to client: CMIOExtensionClient) throws {}

    func disconnect(from client: CMIOExtensionClient) {}

    var availableProperties: Set<CMIOExtensionProperty> {
        [.providerName, .providerManufacturer]
    }

    func providerProperties(forProperties properties: Set<CMIOExtensionProperty>) throws
        -> CMIOExtensionProviderProperties
    {
        let props = CMIOExtensionProviderProperties(dictionary: [:])
        if properties.contains(.providerName) {
            props.name = NadirCameraConstants.providerName
        }
        if properties.contains(.providerManufacturer) {
            props.manufacturer = NadirCameraConstants.providerManufacturer
        }
        return props
    }

    func setProviderProperties(_ providerProperties: CMIOExtensionProviderProperties) throws {}
}
