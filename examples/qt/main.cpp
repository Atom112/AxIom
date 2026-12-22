// Minimal Qt6 Core host example: event loop, GUI-thread-safe handler pool, streaming, cancel.
#include "axiom/AxiomClient.h"

#include <QCoreApplication>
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
    quint64 session = 0;
    if (!client->createSession(
                 "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\","
                 "\"tools\":[\"echo\"]}}",
                 &session)
             .is_ok())
        return 1;

    std::mutex m;
    std::condition_variable cv;
    bool release = false;
    bool handler_ok = false;
    int ticks = 0;
    int requests = 0;
    quint64 turn_two = 0;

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
                client->providerEmit(rid,
                    QJsonObject{{QStringLiteral("type"), QStringLiteral("text_delta")},
                                {QStringLiteral("delta"), QStringLiteral("AxIom")}});
                client->providerEmit(rid,
                    QJsonObject{{QStringLiteral("type"), QStringLiteral("finish")},
                                {QStringLiteral("reason"), QStringLiteral("stop")}});
                client->providerComplete(rid, nullptr);
            } else {
                // Third turn is cancelled from the main event loop while the bridge waits.
                QTimer::singleShot(50, client, [&]() { client->cancel(session, turn_two); });
            }
        } else if (type == QStringLiteral("subagent.started")) {
            const quint64 child = static_cast<quint64>(
                data.value(QStringLiteral("child_session_id")).toDouble());
            if (child != 0) client->subscribe(child, 0);
        } else if (type == QStringLiteral("text.delta")) {
            std::printf("text: %s\n", data.value(QStringLiteral("delta")).toString().toUtf8().constData());
            std::fflush(stdout);
        } else if (type == QStringLiteral("turn.completed")) {
            std::printf("turn completed\n");
            auto submitted = client->submit(session, "{\"text\":\"cancel me\"}");
            if (submitted.is_ok()) turn_two = *submitted;
        } else if (type == QStringLiteral("turn.cancelled")) {
            std::printf("turn cancelled; handler_ok=%d ticks=%d\n", handler_ok ? 1 : 0, ticks);
            std::fflush(stdout);
            if (!handler_ok || ticks == 0) app.exit(2);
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
