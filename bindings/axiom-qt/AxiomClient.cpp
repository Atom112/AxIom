#include "AxiomClient.h"

#include <QJsonArray>
#include <QJsonDocument>
#include <QMetaObject>
#include <QPointer>
#include <QSemaphore>

#include <chrono>
#include <exception>

static QJsonObject permissionDeniedOutput(const QString& message) {
    QJsonObject error;
    error.insert(QStringLiteral("code"), QStringLiteral("permission_denied"));
    error.insert(QStringLiteral("message"), message);
    QJsonObject output;
    output.insert(QStringLiteral("is_error"), true);
    output.insert(QStringLiteral("error"), error);
    return output;
}

static QJsonObject denyResponse(const QString& message) {
    QJsonObject result;
    result.insert(QStringLiteral("output"), permissionDeniedOutput(message));
    QJsonObject response;
    response.insert(QStringLiteral("result"), result);
    return response;
}

static QJsonObject invokeHandlerOutput(const std::function<QJsonValue(const QJsonObject&)>& handler,
                                       const QJsonObject& args) {
    QJsonObject output;
    try {
        const QJsonValue result = handler(args);
        output.insert(QStringLiteral("is_error"), false);
        output.insert(QStringLiteral("result"), result);
    } catch (const std::exception&) {
        QJsonObject error;
        error.insert(QStringLiteral("code"), QStringLiteral("internal"));
        error.insert(QStringLiteral("message"), QStringLiteral("tool handler failed"));
        output.insert(QStringLiteral("is_error"), true);
        output.insert(QStringLiteral("error"), error);
    } catch (...) {
        QJsonObject error;
        error.insert(QStringLiteral("code"), QStringLiteral("internal"));
        error.insert(QStringLiteral("message"), QStringLiteral("tool handler failed"));
        output.insert(QStringLiteral("is_error"), true);
        output.insert(QStringLiteral("error"), error);
    }
    return output;
}

class StreamWorker : public QThread {
public:
    StreamWorker(QPointer<AxiomClient> client, quint64 session_id,
                 std::shared_ptr<axiom::EventStream> stream)
        : client_(client), session_id_(session_id), stream_(std::move(stream)) {}

    ~StreamWorker() override {
        if (stream_) {
            stream_->close();
            stream_.reset();
        }
    }

    void ack() { ack_.release(1); }

protected:
    void run() override {
        while (!isInterruptionRequested()) {
            if (!stream_) break;
            auto result = stream_->poll(250);
            if (result.code == AXIOM_POLL_TIMEOUT) {
                continue;
            }
            if (!result.is_ok()) {
                break;
            }
            const std::string& raw = *result;
            const QString batch = QString::fromUtf8(raw.data(), static_cast<int>(raw.size()));
            AxiomClient* client = client_.data();
            if (!client) break;
            QMetaObject::invokeMethod(
                client,
                [client, sid = session_id_, batch, self = this]() {
                    client->onBatch(sid, batch, self);
                },
                Qt::QueuedConnection);
            // At most one unconsumed forwarded batch per stream; wait for the GUI ack.
            while (!isInterruptionRequested()) {
                if (ack_.tryAcquire(1, 50)) {
                    break;
                }
            }
        }
        if (stream_) {
            stream_->close();
            stream_.reset();
        }
    }

private:
    QPointer<AxiomClient> client_;
    quint64 session_id_;
    std::shared_ptr<axiom::EventStream> stream_;
    QSemaphore ack_{0};
};

AxiomClient::AxiomClient(std::unique_ptr<axiom::Runtime> runtime, QObject* parent)
    : QObject(parent), runtime_(std::move(runtime)) {
    if (runtime_) {
        auto hook = runtime_->hook_register(
            "{\"kind\":\"on_tool_call\",\"approval_policy\":{\"auto_allow\":[\"read\"]}}");
        if (hook.is_ok()) {
            approval_hook_id_ = *hook;
        }
    }
}

AxiomClient::~AxiomClient() {
    // Final teardown: request all workers to stop, join background shutdown, then release.
    denyAllApprovals();
    if (shutdown_thread_.joinable()) {
        shutdown_thread_.join();
    }
    for (auto& kv : streams_) {
        if (kv.second.worker) {
            kv.second.worker->requestInterruption();
            kv.second.worker->ack();
        }
    }
    for (auto& worker : retiring_workers_) {
        if (worker) {
            worker->requestInterruption();
            worker->ack();
        }
    }
    for (auto& worker : shutting_workers_) {
        if (worker) {
            worker->requestInterruption();
            worker->ack();
        }
    }
    for (auto& kv : streams_) {
        if (kv.second.worker) kv.second.worker->wait();
    }
    for (auto& worker : retiring_workers_) {
        if (worker) worker->wait();
    }
    for (auto& worker : shutting_workers_) {
        if (worker) worker->wait();
    }
    handler_pool_.waitForDone();
    streams_.clear();
    retiring_workers_.clear();
    shutting_workers_.clear();
    if (runtime_ && approval_hook_id_) {
        (void)runtime_->hook_unregister(*approval_hook_id_);
        approval_hook_id_.reset();
    }
    runtime_.reset();
}

axiom::Result<void> AxiomClient::registerProviderBridge(const std::string& bridge_config_json) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    return runtime_->provider_register_bridge(bridge_config_json);
}

axiom::Result<void> AxiomClient::registerHostTool(const std::string& tool_spec_json) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    return runtime_->tool_register(tool_spec_json);
}

axiom::Result<void> AxiomClient::registerAction(
    const std::string& tool_spec_json,
    ActionRisk risk,
    const QString& title,
    std::function<QJsonValue(const QJsonObject&)> handler) {
    const QJsonDocument doc = QJsonDocument::fromJson(QByteArray::fromStdString(tool_spec_json));
    if (!doc.isObject()) {
        return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_ARGUMENT,
                                         "tool spec must be a JSON object");
    }
    const QJsonObject spec = doc.object();
    const QJsonValue name_value = spec.value(QStringLiteral("name"));
    if (!name_value.isString() || name_value.toString().trimmed().isEmpty()) {
        return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_ARGUMENT,
                                         "tool spec name must be a non-empty string");
    }
    if (!handler) {
        return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_ARGUMENT, "action handler is required");
    }
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    const QString risk_text = risk == ActionRisk::Read
                                  ? QStringLiteral("read")
                                  : (risk == ActionRisk::Destructive ? QStringLiteral("destructive")
                                                                     : QStringLiteral("write"));
    QJsonObject action;
    action.insert(QStringLiteral("tool"), spec);
    action.insert(QStringLiteral("title"), title);
    action.insert(QStringLiteral("risk"), risk_text);
    const std::string action_json =
        QJsonDocument(action).toJson(QJsonDocument::Compact).toStdString();
    auto registered = runtime_->action_register(action_json);
    if (!registered.is_ok()) return registered;
    const QString name = name_value.toString();
    std::lock_guard<std::mutex> lock(handlers_mutex_);
    actions_[name] = std::move(handler);
    return axiom::Result<void>::ok();
}

axiom::Result<quint64> AxiomClient::registerHook(const QString& config_json) {
    if (!runtime_) return axiom::Result<quint64>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    auto result = runtime_->hook_register(config_json.toStdString());
    if (!result.is_ok()) return axiom::Result<quint64>::fail(result.code, result.error);
    return axiom::Result<quint64>::ok(static_cast<quint64>(*result));
}

axiom::Result<void> AxiomClient::unregisterHook(quint64 hook_id) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    return runtime_->hook_unregister(static_cast<uint64_t>(hook_id));
}

axiom::Result<void> AxiomClient::respondHook(quint64 request_id, const QJsonObject& response) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    {
        std::lock_guard<std::mutex> lock(approvals_mutex_);
        pending_approvals_.erase(request_id);
    }
    const std::string json =
        QJsonDocument(response).toJson(QJsonDocument::Compact).toStdString();
    return runtime_->hook_respond(static_cast<uint64_t>(request_id), json);
}

void AxiomClient::setInteractiveApproval(bool enabled) {
    std::lock_guard<std::mutex> lock(approvals_mutex_);
    interactive_approval_ = enabled;
}

void AxiomClient::resolveApproval(quint64 invocation_id, bool allow) {
    resolvePendingApproval(invocation_id, allow);
}

void AxiomClient::resolvePendingApproval(quint64 invocation_id, bool allow) {
    quint64 request_id = 0;
    {
        std::lock_guard<std::mutex> lock(approvals_mutex_);
        for (const auto& kv : pending_approvals_) {
            if (kv.second.invocation_id == invocation_id) {
                request_id = kv.first;
                break;
            }
        }
    }
    if (request_id == 0) return;
    QJsonObject response;
    if (allow) {
        response.insert(QStringLiteral("result"), QJsonObject{});
    } else {
        response = denyResponse(QStringLiteral("denied by user"));
    }
    (void)respondHook(request_id, response);
}

void AxiomClient::denyApprovalsForSession(quint64 session_id, std::optional<quint64> turn_id) {
    std::vector<quint64> targets;
    {
        std::lock_guard<std::mutex> lock(approvals_mutex_);
        for (auto it = pending_approvals_.begin(); it != pending_approvals_.end();) {
            const auto& pending = it->second;
            const bool matches_session = pending.session_id == session_id;
            const bool matches_turn = !turn_id.has_value() || pending.turn_id == *turn_id;
            if (matches_session && matches_turn) {
                targets.push_back(it->first);
                it = pending_approvals_.erase(it);
            } else {
                ++it;
            }
        }
    }
    const QJsonObject response = denyResponse(QStringLiteral("denied by user"));
    for (quint64 request_id : targets) {
        if (runtime_) {
            const std::string json =
                QJsonDocument(response).toJson(QJsonDocument::Compact).toStdString();
            (void)runtime_->hook_respond(static_cast<uint64_t>(request_id), json);
        }
    }
}

void AxiomClient::denyAllApprovals() {
    std::vector<quint64> targets;
    {
        std::lock_guard<std::mutex> lock(approvals_mutex_);
        for (const auto& kv : pending_approvals_) targets.push_back(kv.first);
        pending_approvals_.clear();
    }
    const QJsonObject response = denyResponse(QStringLiteral("denied by user"));
    for (quint64 request_id : targets) {
        if (runtime_) {
            const std::string json =
                QJsonDocument(response).toJson(QJsonDocument::Compact).toStdString();
            (void)runtime_->hook_respond(static_cast<uint64_t>(request_id), json);
        }
    }
}

axiom::Result<void> AxiomClient::setContext(quint64 session_id, const QString& text) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    auto session = runtime_->session(static_cast<uint64_t>(session_id));
    if (!session.is_ok()) return axiom::Result<void>::fail(session.code, session.error);
    if (text.isEmpty()) {
        return session->clear_context();
    }
    return session->set_context(text.toStdString());
}

axiom::Result<void> AxiomClient::createSession(const std::string& session_config_json,
                                               quint64* out_session_id) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    if (!out_session_id) {
        return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_ARGUMENT, "out_session_id is null");
    }
    auto result = runtime_->session_create(session_config_json);
    if (!result.is_ok()) return axiom::Result<void>::fail(result.code, result.error);
    *out_session_id = static_cast<quint64>(*result);
    return axiom::Result<void>::ok();
}

axiom::Result<void> AxiomClient::deleteSession(quint64 session_id) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    return runtime_->session_delete(static_cast<uint64_t>(session_id));
}

axiom::Result<quint64> AxiomClient::submit(quint64 session_id, const std::string& input_json) {
    if (!runtime_) return axiom::Result<quint64>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    auto result = runtime_->session_submit(static_cast<uint64_t>(session_id), input_json);
    if (!result.is_ok()) return axiom::Result<quint64>::fail(result.code, result.error);
    return axiom::Result<quint64>::ok(static_cast<quint64>(*result));
}

axiom::Result<void> AxiomClient::submit(quint64 session_id, const std::string& input_json,
                                        quint64* out_turn_id) {
    if (!out_turn_id) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_ARGUMENT, "out_turn_id is null");
    auto result = submit(session_id, input_json);
    if (!result.is_ok()) return axiom::Result<void>::fail(result.code, result.error);
    *out_turn_id = *result;
    return axiom::Result<void>::ok();
}

axiom::Result<void> AxiomClient::cancel(quint64 session_id, quint64 turn_id) {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    auto result = runtime_->session_cancel(static_cast<uint64_t>(session_id),
                                           static_cast<uint64_t>(turn_id));
    if (result.is_ok()) {
        denyApprovalsForSession(session_id, static_cast<quint64>(turn_id));
    }
    return result;
}

axiom::Result<quint64> AxiomClient::restoreSession(const std::string& restore_json) const {
    if (!runtime_) return axiom::Result<quint64>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    auto result = runtime_->session_restore(restore_json);
    if (!result.is_ok()) return axiom::Result<quint64>::fail(result.code, result.error);
    return axiom::Result<quint64>::ok(static_cast<quint64>(*result));
}

axiom::Result<std::string> AxiomClient::listSessionsInfo() const {
    if (!runtime_) {
        return axiom::Result<std::string>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    }
    return runtime_->session_list_info();
}

bool AxiomClient::toolProgress(quint64 invocation_id, const QString& delta) const {
    if (!runtime_) return false;
    return runtime_->tool_progress(static_cast<uint64_t>(invocation_id), delta.toStdString()).is_ok();
}

axiom::Result<void> AxiomClient::cancelInvocation(quint64 session_id,
                                                   quint64 invocation_id) const {
    if (!runtime_) return axiom::Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    auto result = runtime_->session_cancel_invocation(static_cast<uint64_t>(session_id),
                                                      static_cast<uint64_t>(invocation_id));
    // Deny any pending local approval tied to this invocation so it is not left waiting.
    std::vector<quint64> targets;
    {
        std::lock_guard<std::mutex> lock(approvals_mutex_);
        for (auto it = pending_approvals_.begin(); it != pending_approvals_.end();) {
            if (it->second.session_id == session_id
                && it->second.invocation_id == invocation_id) {
                targets.push_back(it->first);
                it = pending_approvals_.erase(it);
            } else {
                ++it;
            }
        }
    }
    const QJsonObject response = denyResponse(QStringLiteral("invocation cancelled"));
    for (quint64 request_id : targets) {
        const std::string json =
            QJsonDocument(response).toJson(QJsonDocument::Compact).toStdString();
        (void)runtime_->hook_respond(static_cast<uint64_t>(request_id), json);
    }
    return result;
}

axiom::Result<std::string> AxiomClient::exportMessages(quint64 session_id) {
    if (!runtime_) {
        return axiom::Result<std::string>::fail(AXIOM_ERROR_INVALID_STATE, "runtime missing");
    }
    return runtime_->session_export_messages(static_cast<uint64_t>(session_id));
}

bool AxiomClient::completeTool(quint64 invocation_id, const QJsonObject& output) {
    if (!runtime_) return false;
    const std::string json =
        QJsonDocument(output).toJson(QJsonDocument::Compact).toStdString();
    return runtime_->tool_complete(static_cast<uint64_t>(invocation_id), json).is_ok();
}

bool AxiomClient::completeToolFromPool(quint64 invocation_id, const QJsonObject& output) {
    return completeTool(invocation_id, output);
}

bool AxiomClient::providerEmit(quint64 request_id, const QJsonObject& chunk) {
    if (!runtime_) return false;
    const std::string json =
        QJsonDocument(chunk).toJson(QJsonDocument::Compact).toStdString();
    return runtime_->provider_emit(static_cast<uint64_t>(request_id), json).is_ok();
}

bool AxiomClient::providerComplete(quint64 request_id, const QJsonObject* error) {
    if (!runtime_) return false;
    std::optional<std::string> error_json;
    if (error) {
        error_json = QJsonDocument(*error).toJson(QJsonDocument::Compact).toStdString();
    }
    return runtime_->provider_complete(static_cast<uint64_t>(request_id), error_json).is_ok();
}

void AxiomClient::registerHandler(const QString& tool_name,
                                  std::function<QJsonValue(const QJsonObject&)> handler) {
    std::lock_guard<std::mutex> lock(handlers_mutex_);
    handlers_[tool_name] = std::move(handler);
}

void AxiomClient::unregisterHandler(const QString& tool_name) {
    std::lock_guard<std::mutex> lock(handlers_mutex_);
    handlers_.erase(tool_name);
}

void AxiomClient::subscribe(quint64 session_id, quint64 after_seq) {
    if (!runtime_ || shutting_down_) return;
    if (streams_.count(session_id)) return;
    auto session = runtime_->session(static_cast<uint64_t>(session_id));
    if (!session.is_ok()) return;
    auto stream = session->subscribe(static_cast<uint64_t>(after_seq));
    if (!stream.is_ok()) return;
    auto shared_stream = std::make_shared<axiom::EventStream>(std::move(*stream));
    auto worker = std::make_shared<StreamWorker>(QPointer<AxiomClient>(this), session_id,
                                                 shared_stream);
    streams_[session_id] = StreamSlot{worker, shared_stream};
    connect(worker.get(), &QThread::finished, this,
            [this, session_id, raw = worker.get()]() { onWorkerFinished(session_id, raw); },
            Qt::QueuedConnection);
    worker->start();
}

void AxiomClient::unsubscribe(quint64 session_id) {
    denyApprovalsForSession(session_id, std::nullopt);
    auto it = streams_.find(session_id);
    if (it == streams_.end()) return;
    auto worker = it->second.worker;
    streams_.erase(it);
    if (worker) {
        retiring_workers_.push_back(worker);
        worker->requestInterruption();
        worker->ack();
    }
}

void AxiomClient::onWorkerFinished(quint64 session_id, StreamWorker* worker) {
    auto it = streams_.find(session_id);
    if (it != streams_.end() && it->second.worker.get() == worker) {
        streams_.erase(it);
        return;
    }
    for (auto rit = retiring_workers_.begin(); rit != retiring_workers_.end(); ++rit) {
        if (rit->get() == worker) {
            retiring_workers_.erase(rit);
            return;
        }
    }
}

void AxiomClient::handleToolInvocation(quint64 session_id, quint64 turn_id, quint64 invocation,
                                       const QString& name, const QJsonObject& args) {
    std::function<QJsonValue(const QJsonObject&)> handler;
    {
        std::lock_guard<std::mutex> lock(handlers_mutex_);
        auto action_it = actions_.find(name);
        if (action_it != actions_.end()) {
            handler = action_it->second;
        } else {
            auto it = handlers_.find(name);
            if (it != handlers_.end()) handler = it->second;
        }
    }
    if (!handler) {
        emit toolRequested(invocation, name, args);
        return;
    }
    QPointer<AxiomClient> self(this);
    handler_pool_.start([self, invocation, handler, args]() {
        AxiomClient* client = self.data();
        if (client) {
            client->completeToolFromPool(invocation, invokeHandlerOutput(handler, args));
        }
    });
}

void AxiomClient::handleHookRequest(const QJsonObject& event_obj, const QJsonObject& data) {
    const quint64 request_id =
        static_cast<quint64>(data.value(QStringLiteral("request_id")).toDouble());
    const QString kind = data.value(QStringLiteral("kind")).toString();
    const QJsonObject payload = data.value(QStringLiteral("payload")).toObject();
    if (kind == QStringLiteral("on_tool_call") && payload.contains(QStringLiteral("approval"))) {
        const QJsonObject approval = payload.value(QStringLiteral("approval")).toObject();
        const QJsonObject call = payload.value(QStringLiteral("call")).toObject();
        const quint64 session_id =
            static_cast<quint64>(event_obj.value(QStringLiteral("session_id")).toDouble());
        const quint64 turn_id =
            static_cast<quint64>(event_obj.value(QStringLiteral("turn_id")).toDouble(0));
        const quint64 invocation =
            static_cast<quint64>(payload.value(QStringLiteral("invocation_id")).toDouble());
        const QString tool_name = call.value(QStringLiteral("name")).toString();
        const QString title = approval.value(QStringLiteral("title")).toString();
        const QString risk = approval.value(QStringLiteral("risk")).toString();
        const QJsonObject args = call.value(QStringLiteral("arguments")).toObject();
        bool interactive = false;
        {
            std::lock_guard<std::mutex> lock(approvals_mutex_);
            interactive = interactive_approval_;
        }
        if (!interactive) {
            (void)respondHook(request_id,
                              denyResponse(QStringLiteral("approval required")));
            return;
        }
        {
            std::lock_guard<std::mutex> lock(approvals_mutex_);
            PendingApproval pending;
            pending.request_id = request_id;
            pending.session_id = session_id;
            pending.turn_id = turn_id;
            pending.invocation_id = invocation;
            pending_approvals_[request_id] = pending;
        }
        emit hookRequested(request_id, kind, payload);
        emit approvalRequested(session_id, invocation, tool_name, title, risk, args);
        return;
    }
    emit hookRequested(request_id, kind, payload);
}

void AxiomClient::onBatch(quint64 session_id, const QString& batch_json, StreamWorker* worker) {
    (void)session_id;
    const QJsonDocument doc = QJsonDocument::fromJson(batch_json.toUtf8());
    const QJsonArray events = doc.array();
    for (const QJsonValue& value : events) {
        const QJsonObject event_obj = value.toObject();
        emit event(event_obj);
        const QString type = event_obj.value(QStringLiteral("type")).toString();
        if (type == QStringLiteral("tool.invocation_requested") && !shutting_down_) {
            const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
            const quint64 invocation =
                static_cast<quint64>(data.value(QStringLiteral("invocation_id")).toDouble());
            const QString name = data.value(QStringLiteral("tool_name")).toString();
            const QJsonObject args = data.value(QStringLiteral("arguments")).toObject();
            const quint64 event_session_id =
                static_cast<quint64>(event_obj.value(QStringLiteral("session_id")).toDouble());
            const quint64 event_turn_id =
                static_cast<quint64>(event_obj.value(QStringLiteral("turn_id")).toDouble(0));
            handleToolInvocation(event_session_id, event_turn_id, invocation, name, args);
        } else if (type == QStringLiteral("hook.request") && !shutting_down_) {
            const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
            handleHookRequest(event_obj, data);
        }
    }
    if (worker) worker->ack();
}

void AxiomClient::shutdown() {
    if (shutting_down_) return;
    shutting_down_ = true;
    denyAllApprovals();
    for (auto& kv : streams_) {
        if (kv.second.worker) {
            shutting_workers_.push_back(kv.second.worker);
            kv.second.worker->requestInterruption();
            kv.second.worker->ack();
        }
    }
    streams_.clear();
    for (auto& worker : retiring_workers_) {
        if (worker) {
            shutting_workers_.push_back(worker);
            worker->requestInterruption();
            worker->ack();
        }
    }
    retiring_workers_.clear();
    std::vector<StreamWorker*> raw_workers;
    raw_workers.reserve(shutting_workers_.size());
    for (auto& worker : shutting_workers_) raw_workers.push_back(worker.get());
    QPointer<AxiomClient> self(this);
    QThreadPool* pool = &handler_pool_;
    shutdown_thread_ = std::thread([self, raw_workers, pool]() {
        for (StreamWorker* worker : raw_workers) {
            if (worker) worker->wait();
        }
        pool->waitForDone();
        AxiomClient* client = self.data();
        if (client) {
            QMetaObject::invokeMethod(
                client,
                [client]() {
                    if (!client) return;
                    // All worker threads and handler-pool tasks have finished; release the runtime
                    // before notifying the host that teardown is complete.
                    if (client->runtime_ && client->approval_hook_id_) {
                        (void)client->runtime_->hook_unregister(*client->approval_hook_id_);
                        client->approval_hook_id_.reset();
                    }
                    client->runtime_.reset();
                    emit client->closed();
                },
                Qt::QueuedConnection);
        }
    });
}

