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

#include <condition_variable>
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
    axiom::Result<void> setContext(quint64 session_id, const QString& text);
    axiom::Result<void> createSession(const std::string& session_config_json,
                                      quint64* out_session_id);
    axiom::Result<void> deleteSession(quint64 session_id);
    axiom::Result<quint64> submit(quint64 session_id, const std::string& input_json);
    axiom::Result<void> submit(quint64 session_id, const std::string& input_json,
                               quint64* out_turn_id);
    axiom::Result<void> cancel(quint64 session_id, quint64 turn_id);
    axiom::Result<std::string> exportMessages(quint64 session_id);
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
    bool completeToolFromPool(quint64 invocation_id, const QJsonObject& output);
    void resolvePendingApproval(quint64 invocation_id, bool allow);
    void denyApprovalsForSession(quint64 session_id, std::optional<quint64> turn_id);
    void denyAllApprovals();

    struct ActionEntry {
        QString title;
        ActionRisk risk;
        std::function<QJsonValue(const QJsonObject&)> handler;
    };
    struct PendingApproval {
        quint64 session_id = 0;
        quint64 turn_id = 0;
        std::mutex m;
        std::condition_variable cv;
        bool decided = false;
        bool allow = false;
    };

    std::unique_ptr<axiom::Runtime> runtime_;
    std::map<quint64, StreamSlot> streams_;
    std::vector<std::shared_ptr<StreamWorker>> retiring_workers_;
    std::vector<std::shared_ptr<StreamWorker>> shutting_workers_;
    std::mutex handlers_mutex_;
    std::map<QString, std::function<QJsonValue(const QJsonObject&)>> handlers_;
    std::map<QString, ActionEntry> actions_;
    std::map<quint64, std::shared_ptr<PendingApproval>> pending_approvals_;
    std::mutex approvals_mutex_;
    bool interactive_approval_ = false;
    QThreadPool handler_pool_;
    bool shutting_down_ = false;
    std::thread shutdown_thread_;
};

#endif  // AXIOM_QT_AXIOMCLIENT_H
