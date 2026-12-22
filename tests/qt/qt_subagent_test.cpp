// Qt adapter test: child-stream subscription, child tool completion, cancellation, and closed().
#include "AxiomClient.h"

#include <QCoreApplication>
#include <QJsonArray>
#include <QJsonObject>
#include <QJsonValue>
#include <QTimer>

#include <atomic>
#include <cstdio>
#include <cstdlib>

#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            std::fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            std::exit(1);                                                        \
        }                                                                        \
    } while (0)

static QJsonObject chunk(const char* type, QJsonObject fields = {}) {
    fields.insert(QStringLiteral("type"), QString::fromUtf8(type));
    return fields;
}

static QString final_text(const QJsonObject& event) {
    const QJsonObject message = event.value(QStringLiteral("data"))
                                    .toObject()
                                    .value(QStringLiteral("final_message"))
                                    .toObject();
    QString text;
    for (const QJsonValue& part : message.value(QStringLiteral("content")).toArray()) {
        text += part.toObject().value(QStringLiteral("text")).toString();
    }
    return text;
}

int main(int argc, char** argv) {
    QCoreApplication app(argc, argv);
    int exit_code = 1;
    auto runtime_result = axiom::Runtime::create("{}");
    CHECK(runtime_result.is_ok());
    auto client = new AxiomClient(std::make_unique<axiom::Runtime>(std::move(*runtime_result)));
    CHECK(client->registerProviderBridge("{\"id\":\"script\"}").is_ok());
    const std::string echo_spec =
        "{\"name\":\"echo\",\"description\":\"Echo\",\"parameters\":{\"type\":\"object\","
        "\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}";
    CHECK(client->registerHostTool(echo_spec).is_ok());
    quint64 root_session = 0;
    CHECK(client->createSession(
              "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\","
              "\"tools\":[\"axiom_spawn_subagent\",\"echo\"]}}",
              &root_session)
              .is_ok());

    quint64 child_session = 0;
    int root_requests = 0;
    int child_requests = 0;
    int phase = 0; // 0: root/child loop, 1: cancel turn
    std::atomic<int> handler_calls{0};
    bool child_subscribed = false;
    bool saw_child_completed = false;
    bool saw_root_completed = false;
    bool saw_cancel_requested = false;
    bool saw_turn_cancelled = false;
    bool saw_closed = false;

    client->registerHandler(QStringLiteral("echo"), [&](const QJsonObject& args) -> QJsonValue {
        handler_calls.fetch_add(1);
        return QJsonValue(args.value(QStringLiteral("text")).toString());
    });

    QObject::connect(client, &AxiomClient::event, client,
                     [&](const QJsonObject& event) {
                         const QString type = event.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event.value(QStringLiteral("data")).toObject();
                         const quint64 session = static_cast<quint64>(
                             event.value(QStringLiteral("session_id")).toDouble());
                         const quint64 turn = static_cast<quint64>(
                             event.value(QStringLiteral("turn_id")).toDouble());
                         if (type == QStringLiteral("subagent.started") &&
                             session == root_session) {
                             child_session = static_cast<quint64>(
                                 data.value(QStringLiteral("child_session_id")).toDouble());
                             CHECK(child_session != 0);
                             child_subscribed = true;
                             client->subscribe(child_session, 0);
                         } else if (type == QStringLiteral("provider.request")) {
                             const quint64 rid = static_cast<quint64>(
                                 data.value(QStringLiteral("request_id")).toDouble());
                             if (session == root_session) {
                                 ++root_requests;
                                 if (phase == 1) {
                                     saw_cancel_requested = true;
                                     QTimer::singleShot(30, client, [&, turn]() {
                                         client->cancel(root_session, turn);
                                     });
                                     return;
                                 }
                                 if (root_requests == 1) {
                                     QJsonObject delta = chunk("tool_call_delta");
                                     delta.insert(QStringLiteral("index"), 0);
                                     delta.insert(QStringLiteral("id"), QStringLiteral("call_spawn"));
                                     delta.insert(QStringLiteral("name"),
                                                  QStringLiteral("axiom_spawn_subagent"));
                                     delta.insert(QStringLiteral("arguments_delta"),
                                                  QStringLiteral("{\"task\":\"child task\"}"));
                                     CHECK(client->providerEmit(rid, delta));
                                     QJsonObject finish = chunk("finish");
                                     finish.insert(QStringLiteral("reason"), QStringLiteral("tool_calls"));
                                     CHECK(client->providerEmit(rid, finish));
                                     CHECK(client->providerComplete(rid, nullptr));
                                 } else {
                                     QJsonObject delta = chunk("text_delta");
                                     delta.insert(QStringLiteral("delta"), QStringLiteral("root-ok"));
                                     CHECK(client->providerEmit(rid, delta));
                                     QJsonObject finish = chunk("finish");
                                     finish.insert(QStringLiteral("reason"), QStringLiteral("stop"));
                                     CHECK(client->providerEmit(rid, finish));
                                     CHECK(client->providerComplete(rid, nullptr));
                                 }
                             } else if (session == child_session) {
                                 ++child_requests;
                                 if (child_requests == 1) {
                                     QJsonObject delta = chunk("tool_call_delta");
                                     delta.insert(QStringLiteral("index"), 0);
                                     delta.insert(QStringLiteral("id"), QStringLiteral("call_child"));
                                     delta.insert(QStringLiteral("name"), QStringLiteral("echo"));
                                     delta.insert(QStringLiteral("arguments_delta"),
                                                  QStringLiteral("{\"text\":\"child-arg\"}"));
                                     CHECK(client->providerEmit(rid, delta));
                                     QJsonObject finish = chunk("finish");
                                     finish.insert(QStringLiteral("reason"), QStringLiteral("tool_calls"));
                                     CHECK(client->providerEmit(rid, finish));
                                     CHECK(client->providerComplete(rid, nullptr));
                                 } else {
                                     QJsonObject delta = chunk("text_delta");
                                     delta.insert(QStringLiteral("delta"), QStringLiteral("child-ok"));
                                     CHECK(client->providerEmit(rid, delta));
                                     QJsonObject finish = chunk("finish");
                                     finish.insert(QStringLiteral("reason"), QStringLiteral("stop"));
                                     CHECK(client->providerEmit(rid, finish));
                                     CHECK(client->providerComplete(rid, nullptr));
                                 }
                             }
                         } else if (type == QStringLiteral("turn.completed")) {
                             if (session == child_session) {
                                 CHECK(final_text(event) == QStringLiteral("child-ok"));
                                 saw_child_completed = true;
                             } else if (session == root_session) {
                                 CHECK(final_text(event) == QStringLiteral("root-ok"));
                                 saw_root_completed = true;
                                 phase = 1;
                                 CHECK(client->submit(root_session,
                                                      "{\"text\":\"cancel me\"}")
                                           .is_ok());
                             }
                         } else if (type == QStringLiteral("turn.cancelled") &&
                                    session == root_session) {
                             saw_turn_cancelled = true;
                             client->shutdown();
                         } else if (type == QStringLiteral("turn.failed") &&
                                    session == root_session) {
                             CHECK(false && "unexpected turn.failed");
                         }
                     });

    QObject::connect(client, &AxiomClient::closed, &app, [&]() {
        saw_closed = true;
        exit_code = 0;
        app.quit();
    });
    QTimer::singleShot(15000, &app, [&]() { app.exit(1); });

    client->subscribe(root_session, 0);
    QTimer::singleShot(20, &app, [&]() {
        CHECK(client->submit(root_session, "{\"text\":\"go\"}").is_ok());
    });
    app.exec();
    CHECK(child_subscribed);
    CHECK(child_session != 0);
    CHECK(saw_child_completed);
    CHECK(saw_root_completed);
    CHECK(saw_cancel_requested);
    CHECK(saw_turn_cancelled);
    CHECK(saw_closed);
    CHECK(root_requests >= 3);
    CHECK(child_requests == 2);
    CHECK(handler_calls.load() == 1);
    std::printf("qt_subagent_test ok\n");
    delete client;
    return exit_code;
}
