// Minimal Qt6 Core host example: event loop, GUI-thread-safe handler pool, streaming, cancel,
// session restore round-trip, tool progress, and per-invocation cancellation.
#include "axiom/AxiomClient.h"

#include <QByteArray>
#include <QCoreApplication>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QTimer>

#include <condition_variable>
#include <cstdio>
#include <mutex>

int main(int argc, char** argv) {
    QCoreApplication app(argc, argv);
    auto rt = axiom::Runtime::create("{}");
    if (!rt.is_ok()) return 1;
    auto client = new AxiomClient(std::make_unique<axiom::Runtime>(std::move(*rt)));
    if (!client->registerProviderBridge("{\"id\":\"script\"}").is_ok()) return 1;
    const std::string echo_spec =
        "{\"name\":\"echo\",\"description\":\"Echo\",\"parameters\":{\"type\":\"object\","
        "\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}";
    if (!client->registerHostTool(echo_spec).is_ok()) return 1;
    const std::string slow_spec =
        "{\"name\":\"slow\",\"description\":\"Slow tool for progress and cancellation\","
        "\"parameters\":{\"type\":\"object\",\"properties\":{},\"additionalProperties\":false}}";
    if (!client->registerHostTool(slow_spec).is_ok()) return 1;
    const std::string session_config =
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\","
        "\"tools\":[\"echo\",\"slow\"]}}";
    quint64 session = 0;
    if (!client->createSession(session_config, &session).is_ok()) return 1;

    std::mutex m;
    std::condition_variable cv;
    bool release = false;
    bool handler_ok = false;
    int ticks = 0;
    int requests = 0;
    quint64 turn_two = 0;
    bool restore_ok = false;
    bool slow_progress_seen = false;
    bool slow_progress_before_completed = false;
    bool slow_completed_seen = false;
    bool slow_cancel_ok = false;

    auto fail = [&](const QString& message) {
        std::fprintf(stderr, "qt example failure: %s\n", message.toUtf8().constData());
        std::fflush(stderr);
        app.exit(2);
    };

    client->registerHandler(QStringLiteral("echo"), [&](const QJsonObject& args) -> QJsonValue {
        std::unique_lock<std::mutex> lock(m);
        handler_ok = cv.wait_for(lock, std::chrono::seconds(2), [&]() { return release; });
        return args.value(QStringLiteral("text"));
    });
    QTimer::singleShot(60, &app, [&]() {
        ++ticks;
        {
            std::lock_guard<std::mutex> lock(m);
            release = true;
        }
        cv.notify_all();
    });
    QTimer::singleShot(15000, &app, [&]() { app.exit(1); });

    // The slow host tool has no registered handler: AxiomClient emits toolRequested so the host
    // reports progress and then cancels only that invocation after the tool.progress event arrives.
    QObject::connect(client, &AxiomClient::toolRequested, client,
                     [&](quint64 invocation, const QString& name, const QJsonObject&) {
        if (name != QLatin1String("slow")) return;
        if (!client->toolProgress(invocation, QStringLiteral("working"))) {
            fail(QStringLiteral("toolProgress failed"));
        }
    });

    QObject::connect(client, &AxiomClient::event, client, [&](const QJsonObject& event) {
        const QString type = event.value(QStringLiteral("type")).toString();
        const QJsonObject data = event.value(QStringLiteral("data")).toObject();
        if (type == QStringLiteral("provider.request")) {
            const quint64 rid = static_cast<quint64>(data.value(QStringLiteral("request_id")).toDouble());
            ++requests;
            if (requests == 1) {
                QJsonObject call{{QStringLiteral("type"), QStringLiteral("tool_call_delta")},
                                 {QStringLiteral("index"), 0},
                                 {QStringLiteral("id"), QStringLiteral("call_1")},
                                 {QStringLiteral("name"), QStringLiteral("echo")},
                                 {QStringLiteral("arguments_delta"),
                                  QStringLiteral("{\"text\":\"AxIom\"}")}};
                client->providerEmit(rid, call);
                client->providerEmit(rid,
                    QJsonObject{{QStringLiteral("type"), QStringLiteral("finish")},
                                {QStringLiteral("reason"), QStringLiteral("tool_calls")}});
                client->providerComplete(rid, nullptr);
            } else if (requests == 2) {
                QJsonObject call{{QStringLiteral("type"), QStringLiteral("tool_call_delta")},
                                 {QStringLiteral("index"), 0},
                                 {QStringLiteral("id"), QStringLiteral("call_slow")},
                                 {QStringLiteral("name"), QStringLiteral("slow")},
                                 {QStringLiteral("arguments_delta"), QStringLiteral("{}")}};
                client->providerEmit(rid, call);
                client->providerEmit(rid,
                    QJsonObject{{QStringLiteral("type"), QStringLiteral("finish")},
                                {QStringLiteral("reason"), QStringLiteral("tool_calls")}});
                client->providerComplete(rid, nullptr);
            } else if (requests == 3) {
                client->providerEmit(rid,
                    QJsonObject{{QStringLiteral("type"), QStringLiteral("text_delta")},
                                {QStringLiteral("delta"), QStringLiteral("AxIom")}});
                client->providerEmit(rid,
                    QJsonObject{{QStringLiteral("type"), QStringLiteral("finish")},
                                {QStringLiteral("reason"), QStringLiteral("stop")}});
                client->providerComplete(rid, nullptr);
            } else {
                // Second turn ("cancel me") is cancelled from the main event loop while the bridge waits.
                QTimer::singleShot(50, client, [&]() { client->cancel(session, turn_two); });
            }
        } else if (type == QStringLiteral("subagent.started")) {
            const quint64 child = static_cast<quint64>(
                data.value(QStringLiteral("child_session_id")).toDouble());
            if (child != 0) client->subscribe(child, 0);
        } else if (type == QStringLiteral("tool.progress")) {
            if (data.value(QStringLiteral("tool_call_id")).toString() == QStringLiteral("call_slow")) {
                slow_progress_seen = true;
                if (!slow_completed_seen) slow_progress_before_completed = true;
                const quint64 invocation =
                    static_cast<quint64>(data.value(QStringLiteral("invocation_id")).toDouble());
                auto cancelled = client->cancelInvocation(session, invocation);
                if (cancelled.is_ok()) {
                    slow_cancel_ok = true;
                } else {
                    fail(QStringLiteral("cancelInvocation failed: %1")
                             .arg(QString::fromStdString(cancelled.error)));
                }
            }
        } else if (type == QStringLiteral("tool.completed")) {
            if (data.value(QStringLiteral("tool_call_id")).toString() == QStringLiteral("call_slow")) {
                slow_completed_seen = true;
                const bool is_error = data.value(QStringLiteral("is_error")).toBool(false);
                const QJsonObject error = data.value(QStringLiteral("error")).toObject();
                if (!is_error || error.value(QStringLiteral("code")).toString() != QStringLiteral("cancelled")) {
                    fail(QStringLiteral("slow tool.completed was not a cancelled error"));
                }
            }
        } else if (type == QStringLiteral("text.delta")) {
            std::printf("text: %s\n", data.value(QStringLiteral("delta")).toString().toUtf8().constData());
            std::fflush(stdout);
        } else if (type == QStringLiteral("turn.completed")) {
            std::printf("turn completed\n");
            if (!restore_ok) {
                // Restore round-trip: export, stop the stream, delete the idle session, restore the
                // preserved ID from the exported history, verify listing, then re-subscribe.
                auto exported = client->exportMessages(session);
                if (!exported.is_ok()) {
                    fail(QStringLiteral("exportMessages failed: %1").arg(QString::fromStdString(exported.error)));
                    return;
                }
                const QJsonDocument exported_doc =
                    QJsonDocument::fromJson(QByteArray::fromStdString(*exported));
                if (!exported_doc.isArray()) {
                    fail(QStringLiteral("exported messages were not a JSON array"));
                    return;
                }
                client->unsubscribe(session);
                auto deleted = client->deleteSession(session);
                if (!deleted.is_ok()) {
                    fail(QStringLiteral("deleteSession failed: %1").arg(QString::fromStdString(deleted.error)));
                    return;
                }
                const QJsonObject profile{
                    {QStringLiteral("provider_id"), QStringLiteral("script")},
                    {QStringLiteral("model"), QStringLiteral("fixture")},
                    {QStringLiteral("tools"), QJsonArray{QStringLiteral("echo"), QStringLiteral("slow")}},
                };
                const QJsonObject restore_json_obj{
                    {QStringLiteral("session_id"), static_cast<qint64>(session)},
                    {QStringLiteral("profile"), profile},
                    {QStringLiteral("messages"), exported_doc.array()},
                };
                const std::string restore_json =
                    QJsonDocument(restore_json_obj).toJson(QJsonDocument::Compact).toStdString();
                auto restored = client->restoreSession(restore_json);
                if (!restored.is_ok()) {
                    fail(QStringLiteral("restoreSession failed: %1").arg(QString::fromStdString(restored.error)));
                    return;
                }
                if (*restored != session) {
                    fail(QStringLiteral("restored session id %1 != %2").arg(*restored).arg(session));
                    return;
                }
                auto listed = client->listSessionsInfo();
                if (!listed.is_ok()) {
                    fail(QStringLiteral("listSessionsInfo failed: %1").arg(QString::fromStdString(listed.error)));
                    return;
                }
                const QJsonDocument list_doc =
                    QJsonDocument::fromJson(QByteArray::fromStdString(*listed));
                bool found = false;
                for (const QJsonValue& value : list_doc.array()) {
                    const QJsonObject entry = value.toObject();
                    if (static_cast<quint64>(entry.value(QStringLiteral("session_id")).toDouble()) != session) {
                        continue;
                    }
                    const QJsonObject listed_profile = entry.value(QStringLiteral("profile")).toObject();
                    if (listed_profile.value(QStringLiteral("provider_id")).toString() == QStringLiteral("script")
                        && listed_profile.value(QStringLiteral("model")).toString() == QStringLiteral("fixture")) {
                        found = true;
                    }
                }
                if (!found) {
                    fail(QStringLiteral("restored session missing from listSessionsInfo"));
                    return;
                }
                restore_ok = true;
                client->subscribe(session, 0);
            }
            if (restore_ok && turn_two == 0) {
                auto submitted = client->submit(session, "{\"text\":\"cancel me\"}");
                if (submitted.is_ok()) {
                    turn_two = *submitted;
                } else {
                    fail(QStringLiteral("submit failed: %1").arg(QString::fromStdString(submitted.error)));
                }
            }
        } else if (type == QStringLiteral("turn.cancelled")) {
            std::printf("turn cancelled; handler_ok=%d ticks=%d restore_ok=%d slow_progress=%d "
                        "slow_progress_before_completed=%d slow_completed=%d slow_cancel=%d\n",
                        handler_ok ? 1 : 0, ticks, restore_ok ? 1 : 0, slow_progress_seen ? 1 : 0,
                        slow_progress_before_completed ? 1 : 0, slow_completed_seen ? 1 : 0,
                        slow_cancel_ok ? 1 : 0);
            std::fflush(stdout);
            if (!handler_ok || ticks == 0) {
                fail(QStringLiteral("barrier handler was not released"));
            } else if (!restore_ok) {
                fail(QStringLiteral("restore round-trip did not complete"));
            } else if (!slow_progress_seen || !slow_progress_before_completed) {
                fail(QStringLiteral("tool.progress did not precede slow tool completion"));
            } else if (!slow_completed_seen || !slow_cancel_ok) {
                fail(QStringLiteral("slow tool invocation was not cancelled"));
            }
            client->shutdown();
        }
    });
    QObject::connect(client, &AxiomClient::closed, &app, [&]() {
        std::printf("closed\n");
        app.quit();
    });
    client->subscribe(session, 0);
    QTimer::singleShot(20, &app, [&]() { client->submit(session, "{\"text\":\"hello\"}"); });
    app.exec();
    delete client;
    return 0;
}
