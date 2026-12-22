#include "AxiomClient.h"

#include <QJsonArray>
#include <QJsonDocument>
#include <QMetaObject>
#include <QPointer>
#include <QSemaphore>

#include <chrono>
#include <exception>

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
    : QObject(parent), runtime_(std::move(runtime)) {}

AxiomClient::~AxiomClient() {
    // Final teardown: request all workers to stop, join background shutdown, then release.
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
    return runtime_->session_cancel(static_cast<uint64_t>(session_id),
                                    static_cast<uint64_t>(turn_id));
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

void AxiomClient::handleToolInvocation(quint64 invocation, const QString& name,
                                       const QJsonObject& args) {
    std::function<QJsonValue(const QJsonObject&)> handler;
    {
        std::lock_guard<std::mutex> lock(handlers_mutex_);
        auto it = handlers_.find(name);
        if (it != handlers_.end()) handler = it->second;
    }
    if (!handler) {
        emit toolRequested(invocation, name, args);
        return;
    }
    QPointer<AxiomClient> self(this);
    handler_pool_.start([self, invocation, handler, args]() {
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
        AxiomClient* client = self.data();
        if (client) {
            client->completeToolFromPool(invocation, output);
        }
    });
}

void AxiomClient::onBatch(quint64 session_id, const QString& batch_json, StreamWorker* worker) {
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
            handleToolInvocation(invocation, name, args);
        }
    }
    if (worker) worker->ack();
}

void AxiomClient::shutdown() {
    if (shutting_down_) return;
    shutting_down_ = true;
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
                    client->runtime_.reset();
                    emit client->closed();
                },
                Qt::QueuedConnection);
        }
    });
}

