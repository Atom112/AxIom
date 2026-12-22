// Qt adapter test: queued events, handler pool off the GUI thread, manual tool fill,
// blocked handler does not freeze the GUI event loop, and graceful shutdown emits closed().
#include "AxiomClient.h"

#include <QCoreApplication>
#include <QJsonArray>
#include <QJsonObject>
#include <QTimer>

#include <atomic>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <mutex>
#include <string>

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
    const std::string manual_spec =
        "{\"name\":\"manual\",\"description\":\"Manual\",\"parameters\":{\"type\":\"object\","
        "\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}";
    CHECK(client->registerHostTool(echo_spec).is_ok());
    CHECK(client->registerHostTool(manual_spec).is_ok());
    quint64 session_id = 0;
    CHECK(client->createSession(
              "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\","
              "\"tools\":[\"echo\",\"manual\"]}}",
              &session_id)
              .is_ok());

    std::mutex barrier_mutex;
    std::condition_variable barrier_cv;
    bool barrier_released = false;
    bool handler_saw_release = false;
    std::atomic<int> handler_calls{0};
    std::atomic<int> manual_signal_calls{0};
    std::atomic<int> provider_requests{0};
    std::atomic<bool> saw_turn_completed{false};
    std::atomic<bool> saw_closed{false};
    std::atomic<bool> timer_ticked{false};

    client->registerHandler(QStringLiteral("echo"), [&](const QJsonObject& args) -> QJsonValue {
        handler_calls.fetch_add(1);
        std::unique_lock<std::mutex> lock(barrier_mutex);
        const bool ok = barrier_cv.wait_for(lock, std::chrono::seconds(3),
                                            [&]() { return barrier_released; });
        handler_saw_release = ok;
        return QJsonValue(args.value(QStringLiteral("text")).toString());
    });

    QObject::connect(client, &AxiomClient::toolRequested, client,
                     [&](quint64 invocation, const QString& name, const QJsonObject& args) {
                         if (name == QStringLiteral("manual") && manual_signal_calls.fetch_add(1) == 0) {
                             QJsonObject output;
                             output.insert(QStringLiteral("is_error"), false);
                             output.insert(QStringLiteral("result"), args.value(QStringLiteral("text")));
                             CHECK(client->completeTool(invocation, output));
                         }
                     });

    QObject::connect(client, &AxiomClient::event, client,
                     [&](const QJsonObject& event) {
                         const QString type = event.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid = static_cast<quint64>(
                                 data.value(QStringLiteral("request_id")).toDouble());
                             const int request_no = ++provider_requests;
                             if (request_no == 1) {
                                 QJsonObject delta = chunk("tool_call_delta");
                                 delta.insert(QStringLiteral("index"), 0);
                                 delta.insert(QStringLiteral("id"), QStringLiteral("call_1"));
                                 delta.insert(QStringLiteral("name"), QStringLiteral("echo"));
                                 delta.insert(QStringLiteral("arguments_delta"),
                                              QStringLiteral("{\"text\":\"AxIom\"}"));
                                 CHECK(client->providerEmit(rid, delta));
                                 QJsonObject finish = chunk("finish");
                                 finish.insert(QStringLiteral("reason"), QStringLiteral("tool_calls"));
                                 CHECK(client->providerEmit(rid, finish));
                                 CHECK(client->providerComplete(rid, nullptr));
                             } else if (request_no == 2) {
                                 QJsonObject delta = chunk("tool_call_delta");
                                 delta.insert(QStringLiteral("index"), 0);
                                 delta.insert(QStringLiteral("id"), QStringLiteral("call_2"));
                                 delta.insert(QStringLiteral("name"), QStringLiteral("manual"));
                                 delta.insert(QStringLiteral("arguments_delta"),
                                              QStringLiteral("{\"text\":\"S\"}"));
                                 CHECK(client->providerEmit(rid, delta));
                                 QJsonObject finish = chunk("finish");
                                 finish.insert(QStringLiteral("reason"), QStringLiteral("tool_calls"));
                                 CHECK(client->providerEmit(rid, finish));
                                 CHECK(client->providerComplete(rid, nullptr));
                             } else {
                                 QJsonObject delta = chunk("text_delta");
                                 delta.insert(QStringLiteral("delta"), QStringLiteral("done"));
                                 CHECK(client->providerEmit(rid, delta));
                                 QJsonObject finish = chunk("finish");
                                 finish.insert(QStringLiteral("reason"), QStringLiteral("stop"));
                                 CHECK(client->providerEmit(rid, finish));
                                 CHECK(client->providerComplete(rid, nullptr));
                             }
                         } else if (type == QStringLiteral("turn.completed")) {
                             saw_turn_completed.store(true);
                             auto exported = client->exportMessages(session_id);
                             CHECK(exported.is_ok());
                             CHECK(exported->find("AxIom") != std::string::npos);
                             CHECK(exported->find("manual") != std::string::npos);
                            CHECK(exported->find("call_2") != std::string::npos);
                             CHECK(exported->find("done") != std::string::npos);
                             QTimer::singleShot(0, client, [&]() { client->shutdown(); });
                         } else if (type == QStringLiteral("turn.failed") ||
                                    type == QStringLiteral("turn.cancelled")) {
                             CHECK(false && "unexpected terminal event");
                         }
                     });

    QObject::connect(client, &AxiomClient::closed, &app, [&]() {
        saw_closed.store(true);
        exit_code = 0;
        app.quit();
    });

    // Release the blocked handler from the GUI event loop; proves GUI is not blocked.
    QTimer::singleShot(80, &app, [&]() {
        timer_ticked.store(true);
        {
            std::lock_guard<std::mutex> lock(barrier_mutex);
            barrier_released = true;
        }
        barrier_cv.notify_all();
    });
    QTimer::singleShot(15000, &app, [&]() { app.exit(1); });

    client->subscribe(session_id, 0);
    QTimer::singleShot(20, &app, [&]() {
        CHECK(client->submit(session_id, "{\"text\":\"go\"}").is_ok());
    });
    app.exec();
    CHECK(timer_ticked.load());
    CHECK(handler_saw_release);
    CHECK(handler_calls.load() == 1);
    CHECK(manual_signal_calls.load() == 1);
    CHECK(saw_turn_completed.load());
    CHECK(saw_closed.load());
    std::printf("qt_client_test ok\n");
    delete client;
    return exit_code;
}
