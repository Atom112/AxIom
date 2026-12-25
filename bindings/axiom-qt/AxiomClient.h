// Qt6 Core adapter for AxIom: QObject client, per-stream polling threads, queued signals,
// and a dedicated handler thread pool. Depends only on Qt6::Core and axiom.hpp.
#ifndef AXIOM_QT_AXIOMCLIENT_H
#define AXIOM_QT_AXIOMCLIENT_H

#include "axiom/axiom.hpp"

#include <QJsonObject>
#include <QJsonValue>
#include <QObject>
#include <QString>
#include <QThreadPool>

#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <thread>
#include <vector>

class StreamWorker;

class AxiomClient : public QObject {
    Q_OBJECT
public:
    explicit AxiomClient(std::unique_ptr<axiom::Runtime> runtime, QObject* parent = nullptr);
    ~AxiomClient() override;

    enum class ActionRisk { Read, Write, Destructive };

    axiom::Result<void> registerProviderBridge(const std::string& bridge_config_json);
    axiom::Result<void> registerHostTool(const std::string& tool_spec_json);
    axiom::Result<void> registerAction(const std::string& tool_spec_json,
                                       ActionRisk risk,
                                       const QString& title,
                                       std::function<QJsonValue(const QJsonObject&)> handler);
    void setInteractiveApproval(bool enabled);
    void resolveApproval(quint64 invocation_id, bool allow);
    /// Registers a host hook from a `HookConfig` JSON string.
    axiom::Result<quint64> registerHook(const QString& config_json);
    /// Unregisters a host hook by ID.
    axiom::Result<void> unregisterHook(quint64 hook_id);
    /// Answers a pending `hook.request` with a `HookResponse` JSON object.
    axiom::Result<void> respondHook(quint64 request_id, const QJsonObject& response);
    axiom::Result<void> setContext(quint64 session_id, const QString& text);
    axiom::Result<void> createSession(const std::string& session_config_json,
                                      quint64* out_session_id);
    axiom::Result<void> deleteSession(quint64 session_id);
    axiom::Result<quint64> submit(quint64 session_id, const std::string& input_json);
    axiom::Result<void> submit(quint64 session_id, const std::string& input_json,
                               quint64* out_turn_id);
    axiom::Result<void> cancel(quint64 session_id, quint64 turn_id);
    /// Restores a session with a preserved ID from {"session_id","profile","messages"} JSON.
    axiom::Result<quint64> restoreSession(const std::string& restore_json) const;
    /// Lists {session_id, profile} entries as a JSON array string.
    axiom::Result<std::string> listSessionsInfo() const;
    axiom::Result<std::string> exportMessages(quint64 session_id);
    /// Emits one bounded tool.progress delta for an active invocation.
    bool toolProgress(quint64 invocation_id, const QString& delta) const;
    /// Cancels one active invocation without cancelling its turn.
    axiom::Result<void> cancelInvocation(quint64 session_id, quint64 invocation_id) const;
    bool completeTool(quint64 invocation_id, const QJsonObject& output);
    bool providerEmit(quint64 request_id, const QJsonObject& chunk);
    bool providerComplete(quint64 request_id, const QJsonObject* error = nullptr);

    /// Starts at most one consumer worker for the session, polling with 250ms timeouts.
    void subscribe(quint64 session_id, quint64 after_seq = 0);
    /// Requests the stream worker to stop; the worker closes its cursor itself.
    void unsubscribe(quint64 session_id);

    void registerHandler(const QString& tool_name,
                         std::function<QJsonValue(const QJsonObject&)> handler);
    void unregisterHandler(const QString& tool_name);

    /// Requests graceful shutdown; `closed()` is emitted after all workers and pool tasks finish.
    void shutdown();
    bool isShuttingDown() const { return shutting_down_; }

signals:
    void event(const QJsonObject& event);
    void toolRequested(quint64 invocation, const QString& name, const QJsonObject& args);
    void hookRequested(quint64 request_id, const QString& kind, const QJsonObject& payload);
    void approvalRequested(quint64 session_id, quint64 invocation, const QString& tool_name,
                           const QString& title, const QString& risk,
                           const QJsonObject& arguments);
    void closed();

private:
    friend class StreamWorker;
    struct StreamSlot {
        std::shared_ptr<StreamWorker> worker;
        std::shared_ptr<axiom::EventStream> stream;
    };

    void onBatch(quint64 session_id, const QString& batch_json, StreamWorker* worker);
    void onWorkerFinished(quint64 session_id, StreamWorker* worker);
    void handleToolInvocation(quint64 session_id, quint64 turn_id, quint64 invocation,
                              const QString& name, const QJsonObject& args);
    void handleHookRequest(const QJsonObject& event_obj, const QJsonObject& data);
    bool completeToolFromPool(quint64 invocation_id, const QJsonObject& output);
    void resolvePendingApproval(quint64 invocation_id, bool allow);
    void denyApprovalsForSession(quint64 session_id, std::optional<quint64> turn_id);
    void denyAllApprovals();

    struct PendingApproval {
        quint64 request_id = 0;
        quint64 session_id = 0;
        quint64 turn_id = 0;
        quint64 invocation_id = 0;
    };

    std::unique_ptr<axiom::Runtime> runtime_;
    std::optional<quint64> approval_hook_id_;
    std::map<quint64, StreamSlot> streams_;
    std::vector<std::shared_ptr<StreamWorker>> retiring_workers_;
    std::vector<std::shared_ptr<StreamWorker>> shutting_workers_;
    std::mutex handlers_mutex_;
    std::map<QString, std::function<QJsonValue(const QJsonObject&)>> handlers_;
    std::map<QString, std::function<QJsonValue(const QJsonObject&)>> actions_;
    mutable std::map<quint64, PendingApproval> pending_approvals_;
    mutable std::mutex approvals_mutex_;
    bool interactive_approval_ = false;
    QThreadPool handler_pool_;
    bool shutting_down_ = false;
    std::thread shutdown_thread_;
};

#endif  // AXIOM_QT_AXIOMCLIENT_H
