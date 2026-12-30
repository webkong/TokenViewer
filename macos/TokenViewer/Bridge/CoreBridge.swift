import Foundation

struct CodexHomeInfo: Codable, Hashable, Identifiable, Sendable {
    let path: String
    let source: String
    let exists: Bool
    let hasSessions: Bool
    let hasAuth: Bool
    let hasConfig: Bool
    let isUserConfigured: Bool

    var id: String { path }
}

private struct CodexHomesUpdateResponse: Codable {
    let ok: Bool
    let homes: [CodexHomeInfo]?
    let error: String?
}

private struct SetPricingResponse: Codable {
    let ok: Bool
    let models: Int?
    let error: String?
}

/// Swift wrapper around the Rust FFI core.
/// Calls using the mutable Rust handle are serialized so the handle is
/// never accessed concurrently from the main thread and background sync tasks.
final class CoreBridge: @unchecked Sendable {
    static let shared = CoreBridge()

    private let dbPath: String
    private var handle: OpaquePointer?
    private let queue = DispatchQueue(label: "com.tokenviewer.core")

    // Scans own a second connection. Operations touching both domains (Device
    // Sync, shutdown) always enter scanQueue first, then the mutable core queue.
    private let scanQueue = DispatchQueue(label: "com.tokenviewer.scans", qos: .utility)
    private var scanner: OpaquePointer?

    private init() {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        dbPath = "\(home)/.tokenviewer/data.db"
        handle = tt_init(dbPath)
        scanner = tt_scan_open(handle)
    }

    var isReady: Bool { queue.sync { handle != nil } }

    /// Explicitly tear down the Rust handle (flushes SQLite WAL). Call on app quit.
    func shutdown() {
        scanQueue.sync {
            if let scanner { tt_scan_close(scanner) }
            scanner = nil
            queue.sync {
                if let h = handle { tt_destroy(h) }
                handle = nil
            }
        }
    }

    private func scan(
        _ operation: (OpaquePointer) -> UnsafeMutablePointer<CChar>?,
        fallback: (OpaquePointer) -> UnsafeMutablePointer<CChar>?
    ) -> Data? {
        scanQueue.sync {
            // A second connection can fail under resource pressure. Preserve
            // the original serialized path in that case.
            guard let scanner else { return call(fallback) }
            guard let ptr = operation(scanner) else { return nil }
            defer { tt_free_string(ptr) }
            return Data(bytes: ptr, count: strlen(ptr))
        }
    }

    func syncAll() -> Data? {
        scan({ tt_scan_usage($0, 0) }, fallback: tt_sync_all)
    }

    func getCodexHomes(force: Bool = false) -> [CodexHomeInfo] {
        guard let data = call({ tt_get_codex_homes($0, force ? 1 : 0) }) else { return [] }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return (try? decoder.decode([CodexHomeInfo].self, from: data)) ?? []
    }

    func setCodexAdditionalHomes(_ paths: [String]) -> Result<[CodexHomeInfo], Error> {
        guard let payload = try? JSONEncoder().encode(paths),
              let json = String(data: payload, encoding: .utf8),
              let data = scanQueue.sync(execute: {
                  call { handle in
                      json.withCString { tt_set_codex_additional_homes(handle, $0) }
                  }
              }) else {
            return .failure(CoreBridgeError.invalidResponse)
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let response = try? decoder.decode(CodexHomesUpdateResponse.self, from: data) else {
            return .failure(CoreBridgeError.invalidResponse)
        }
        if response.ok {
            return .success(response.homes ?? [])
        }
        return .failure(CoreBridgeError.operationFailed(response.error ?? "Unknown error"))
    }

    /// Install a LiteLLM pricing table into the Rust runtime. `json` is a JSON
    /// object of model -> { input_cost_per_token, output_cost_per_token, ... }.
    /// Runs on the serial queue (harmless — the pricing table is a process-global
    /// static) and returns the number of models installed on success.
    func setPricing(_ json: String) -> Result<Int, Error> {
        let data: Data? = queue.sync {
            guard let ptr = json.withCString({ tt_set_pricing($0) }) else { return nil }
            defer { tt_free_string(ptr) }
            return Data(bytes: ptr, count: strlen(ptr))
        }
        guard let data else { return .failure(CoreBridgeError.invalidResponse) }
        guard let response = try? JSONDecoder().decode(SetPricingResponse.self, from: data) else {
            return .failure(CoreBridgeError.invalidResponse)
        }
        if response.ok {
            return .success(response.models ?? 0)
        }
        return .failure(CoreBridgeError.operationFailed(response.error ?? "Unknown error"))
    }

    func rebuildAll() -> Data? {
        scan({ tt_scan_usage($0, 1) }, fallback: tt_rebuild_all)
    }

    func getAgentStatus() -> Data? {
        call { tt_get_agent_status($0) }
    }

    func agentMetadata() -> Data? {
        call { tt_agent_metadata($0) }
    }

    /// Only the immutable path crosses this boundary. Rust opens a private
    /// read-only connection so a parser or session scan cannot block the read.
    private func readSnapshot(_ request: [String: Any]) -> Data? {
        guard let json = try? JSONSerialization.data(withJSONObject: request),
              let ptr = tt_read_snapshot(dbPath, String(decoding: json, as: UTF8.self)) else { return nil }
        defer { tt_free_string(ptr) }
        return Data(bytes: ptr, count: strlen(ptr))
    }

    func dashboard(from: String, to: String, hourly: Bool, source: String, history: UsageQueryRange?) -> Data? {
        var request: [String: Any] = [
            "kind": "dashboard", "from": from, "to": to, "hourly": hourly, "source": source
        ]
        if let history { request["history"] = [history.from, history.to] }
        return readSnapshot(request)
    }

    func historyDetails() -> Data? {
        readSnapshot(["kind": "history_details"])
    }

    // MARK: Sessions

    func sessionsScan() -> Data? {
        scan(tt_scan_sessions, fallback: tt_sessions_scan)
    }

    func sessionsList(source: String, offset: Int32, limit: Int32) -> Data? {
        readSnapshot(["kind": "sessions", "source": source, "offset": offset, "limit": limit])
    }

    func sessionsCount(source: String) -> Int {
        guard let data = readSnapshot(["kind": "session_count", "source": source]) else { return 0 }
        struct Count: Codable { let count: Int }
        return (try? JSONDecoder().decode(Count.self, from: data))?.count ?? 0
    }

    func sessionsSources() -> [String] {
        guard let data = readSnapshot(["kind": "session_sources"]) else { return [] }
        return (try? JSONDecoder().decode([String].self, from: data)) ?? []
    }

    func sessionsRename(id: String, title: String) -> Bool {
        guard let data = call({ tt_sessions_rename($0, id, title) }) else { return false }
        struct RenameResult: Codable { let ok: Bool }
        return (try? JSONDecoder().decode(RenameResult.self, from: data))?.ok ?? false
    }

    /// Run an FFI call on the serial queue, copy the returned C string into Data,
    /// and free it. Returns nil if the handle is gone or the call returns null.
    func call(_ body: (OpaquePointer) -> UnsafeMutablePointer<CChar>?) -> Data? {
        queue.sync {
            guard let h = handle, let ptr = body(h) else { return nil }
            defer { tt_free_string(ptr) }
            return Data(bytes: ptr, count: strlen(ptr))
        }
    }

    /// Device Sync may replace both usage and Skills. Serialize it with both
    /// queues, while ordinary Skills reads remain independent of log scans.
    func callAsync(
        _ body: @escaping @Sendable (OpaquePointer) -> UnsafeMutablePointer<CChar>?
    ) async -> Data? {
        await withCheckedContinuation { continuation in
            scanQueue.async { [self] in
                continuation.resume(returning: call(body))
            }
        }
    }
}

private enum CoreBridgeError: LocalizedError {
    case invalidResponse
    case operationFailed(String)

    var errorDescription: String? {
        switch self {
        case .invalidResponse: return "Invalid core response"
        case .operationFailed(let message): return message
        }
    }
}
