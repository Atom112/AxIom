// Qt adapter action tests: risk-gated action execution, interactive approvals, and session context.
#include "AxiomClient.h"

#include <QCoreApplication>
#include <QElapsedTimer>
#include <QEventLoop>
#include <QJsonArray>
#include <QJsonObject>

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <functional>
#include <memory>
#include <string>
#include <thread>
#include <vector>

#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            std::fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            std::exit(1);                                                        \
        }                                                                        \
    } while (0)

static const std::string kReadSpec =
    "{\"name\":\"read_tool\",\"description\":\"Read\",\"parameters\":{\"type\":\"object\","
    "\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}";
static const std::string kWriteSpec =
    "{\"name\":\"write_tool\",\"description\":\"Write\",\"parameters\":{\"type\":\"object\","
    "\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}";

static QJsonObject chunk(const char* type, QJsonObject fields = {}) {
    fields.insert(QStringLiteral("type"), QString::fromUtf8(type));
    return fields;
}

static void sendToolCall(AxiomClient* client, quint64 request_id, const char* call_id,
                         const char* tool_name, const char* arguments_json) {
    QJsonObject delta = chunk("tool_call_delta");
    delta.insert(QStringLiteral("index"), 0);
    delta.insert(QStringLiteral("id"), QString::fromUtf8(call_id));
    delta.insert(QStringLiteral("name"), QString::fromUtf8(tool_name));
    delta.insert(QStringLiteral("arguments_delta"), QString::fromUtf8(arguments_json));
    CHECK(client->providerEmit(request_id, delta));
    QJsonObject finish = chunk("finish");
    finish.insert(QStringLiteral("reason"), QStringLiteral("tool_calls"));
    CHECK(client->providerEmit(request_id, finish));
    CHECK(client->providerComplete(request_id, nullptr));
}

static void sendText(AxiomClient* client, quint64 request_id, const char* text) {
    QJsonObject delta = chunk("text_delta");
    delta.insert(QStringLiteral("delta"), QString::fromUtf8(text));
    CHECK(client->providerEmit(request_id, delta));
    QJsonObject finish = chunk("finish");
    finish.insert(QStringLiteral("reason"), QStringLiteral("stop"));
    CHECK(client->providerEmit(request_id, finish));
    CHECK(client->providerComplete(request_id, nullptr));
}

static bool waitFor(const std::function<bool()>& predicate, int timeout_ms) {
    QElapsedTimer timer;
    timer.start();
    while (!predicate() && timer.elapsed() < timeout_ms) {
        QCoreApplication::processEvents(QEventLoop::AllEvents, 20);
        std::this_thread::sleep_for(std::chrono::milliseconds(2));
    }
    QCoreApplication::processEvents(QEventLoop::AllEvents, 20);
    return predicate();
}

static std::unique_ptr<AxiomClient> makeClient() {
    auto runtime_result = axiom::Runtime::create("{}");
    CHECK(runtime_result.is_ok());
    auto client = std::make_unique<AxiomClient>(
        std::make_unique<axiom::Runtime>(std::move(*runtime_result)));
    CHECK(client->registerProviderBridge("{\"id\":\"script\"}").is_ok());
    return client;
}

static quint64 createSession(AxiomClient* client, const char* config_json) {
    quint64 session_id = 0;
    CHECK(client->createSession(config_json, &session_id).is_ok());
    return session_id;
}

static bool hasSystemMessage(const QJsonObject& event_obj, const QString& expected) {
    const QJsonObject request =
        event_obj.value(QStringLiteral("data")).toObject().value(QStringLiteral("request")).toObject();
    const QJsonArray messages = request.value(QStringLiteral("messages")).toArray();
    for (const QJsonValue& value : messages) {
        const QJsonObject message = value.toObject();
        if (message.value(QStringLiteral("role")).toString() != QStringLiteral("system")) continue;
        const QJsonArray content = message.value(QStringLiteral("content")).toArray();
        if (!content.isEmpty()
            && content.at(0).toObject().value(QStringLiteral("text")).toString() == expected) {
            return true;
        }
    }
    return false;
}

static void testReadActionRunsWithoutApproval() {
    auto client = makeClient();
    std::atomic<int> handler_calls{0};
    std::atomic<int> approvals{0};
    CHECK(client->registerAction(
                     kReadSpec, AxiomClient::ActionRisk::Read, QStringLiteral("Read tool"),
                     [&](const QJsonObject& args) -> QJsonValue {
                         handler_calls.fetch_add(1);
                         return args.value(QStringLiteral("text"));
                     })
              .is_ok());
    const quint64 sid = createSession(
        client.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[\"read_tool\"]}}");
    std::vector<QJsonObject> completed;
    bool terminal = false;
    int requests = 0;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid =
                                 static_cast<quint64>(data.value(QStringLiteral("request_id")).toDouble());
                             if (++requests == 1) {
                                 sendToolCall(client.get(), rid, "call_1", "read_tool",
                                              "{\"text\":\"R\"}");
                             } else {
                                 sendText(client.get(), rid, "done");
                             }
                         } else if (type == QStringLiteral("tool.completed")) {
                             completed.push_back(data);
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal = true;
                         }
                     });
    QObject::connect(client.get(), &AxiomClient::approvalRequested, client.get(),
                     [&](quint64, quint64, const QString&, const QString&, const QString&,
                         const QJsonObject&) { approvals.fetch_add(1); });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal; }, 5000));
    CHECK(handler_calls.load() == 1);
    CHECK(approvals.load() == 0);
    CHECK(completed.size() == 1);
    CHECK(completed[0].value(QStringLiteral("is_error")).toBool() == false);
    CHECK(completed[0].value(QStringLiteral("result")).toString() == QStringLiteral("R"));
}

static void testWriteDeniedWhenApprovalDisabled() {
    auto client = makeClient();
    std::atomic<int> handler_calls{0};
    std::atomic<int> approvals{0};
    CHECK(client->registerAction(
                     kWriteSpec, AxiomClient::ActionRisk::Write, QStringLiteral("Write tool"),
                     [&](const QJsonObject& args) -> QJsonValue {
                         handler_calls.fetch_add(1);
                         return args.value(QStringLiteral("text"));
                     })
              .is_ok());
    const quint64 sid = createSession(
        client.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[\"write_tool\"]}}");
    std::vector<QJsonObject> completed;
    bool terminal = false;
    int requests = 0;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid =
                                 static_cast<quint64>(data.value(QStringLiteral("request_id")).toDouble());
                             if (++requests == 1) {
                                 sendToolCall(client.get(), rid, "call_1", "write_tool",
                                              "{\"text\":\"W\"}");
                             } else {
                                 sendText(client.get(), rid, "recovered");
                             }
                         } else if (type == QStringLiteral("tool.completed")) {
                             completed.push_back(data);
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal = true;
                         }
                     });
    QObject::connect(client.get(), &AxiomClient::approvalRequested, client.get(),
                     [&](quint64, quint64, const QString&, const QString&, const QString&,
                         const QJsonObject&) { approvals.fetch_add(1); });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal; }, 5000));
    CHECK(handler_calls.load() == 0);
    CHECK(approvals.load() == 0);
    CHECK(requests == 2);
    CHECK(completed.size() == 1);
    CHECK(completed[0].value(QStringLiteral("is_error")).toBool() == true);
    const QJsonObject error = completed[0].value(QStringLiteral("error")).toObject();
    CHECK(error.value(QStringLiteral("code")).toString() == QStringLiteral("permission_denied"));
    CHECK(error.value(QStringLiteral("message")).toString() == QStringLiteral("approval required"));
}

static void runInteractiveWrite(bool allow) {
    auto client = makeClient();
    client->setInteractiveApproval(true);
    std::atomic<int> handler_calls{0};
    std::atomic<int> approvals{0};
    quint64 approval_session = 0;
    QString approval_name;
    QString approval_title;
    QString approval_risk;
    QJsonObject approval_args;
    CHECK(client->registerAction(
                     kWriteSpec, AxiomClient::ActionRisk::Write, QStringLiteral("Write tool"),
                     [&](const QJsonObject& args) -> QJsonValue {
                         handler_calls.fetch_add(1);
                         return args.value(QStringLiteral("text"));
                     })
              .is_ok());
    const quint64 sid = createSession(
        client.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[\"write_tool\"]}}");
    std::vector<QJsonObject> completed;
    bool terminal = false;
    int requests = 0;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid =
                                 static_cast<quint64>(data.value(QStringLiteral("request_id")).toDouble());
                             if (++requests == 1) {
                                 sendToolCall(client.get(), rid, "call_1", "write_tool",
                                              "{\"text\":\"W\"}");
                             } else {
                                 sendText(client.get(), rid, "recovered");
                             }
                         } else if (type == QStringLiteral("tool.completed")) {
                             completed.push_back(data);
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal = true;
                         }
                     });
    QObject::connect(client.get(), &AxiomClient::approvalRequested, client.get(),
                     [&](quint64 session_id, quint64 invocation, const QString& tool_name,
                         const QString& title, const QString& risk, const QJsonObject& args) {
                         approvals.fetch_add(1);
                         approval_session = session_id;
                         approval_name = tool_name;
                         approval_title = title;
                         approval_risk = risk;
                         approval_args = args;
                         client->resolveApproval(invocation, allow);
                     });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal; }, 5000));
    CHECK(approvals.load() == 1);
    CHECK(approval_session == sid);
    CHECK(approval_name == QStringLiteral("write_tool"));
    CHECK(approval_title == QStringLiteral("Write tool"));
    CHECK(approval_risk == QStringLiteral("write"));
    CHECK(approval_args.value(QStringLiteral("text")).toString() == QStringLiteral("W"));
    CHECK(completed.size() == 1);
    if (allow) {
        CHECK(handler_calls.load() == 1);
        CHECK(completed[0].value(QStringLiteral("is_error")).toBool() == false);
        CHECK(completed[0].value(QStringLiteral("result")).toString() == QStringLiteral("W"));
    } else {
        CHECK(handler_calls.load() == 0);
        CHECK(completed[0].value(QStringLiteral("is_error")).toBool() == true);
        const QJsonObject error = completed[0].value(QStringLiteral("error")).toObject();
        CHECK(error.value(QStringLiteral("code")).toString() == QStringLiteral("permission_denied"));
        CHECK(error.value(QStringLiteral("message")).toString() == QStringLiteral("denied by user"));
    }
}

static void testSetContext() {
    auto client = makeClient();
    const quint64 sid = createSession(
        client.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[]}}");
    CHECK(client->setContext(sid, QStringLiteral("APP-STATE")).is_ok());
    bool first_has_context = false;
    bool second_has_context = true;
    int requests = 0;
    int terminals = 0;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid = static_cast<quint64>(
                                 event_obj.value(QStringLiteral("data"))
                                     .toObject()
                                     .value(QStringLiteral("request_id"))
                                     .toDouble());
                             if (++requests == 1) {
                                 first_has_context =
                                     hasSystemMessage(event_obj, QStringLiteral("APP-STATE"));
                                 sendText(client.get(), rid, "one");
                             } else if (requests == 2) {
                                 second_has_context =
                                     hasSystemMessage(event_obj, QStringLiteral("APP-STATE"));
                                 sendText(client.get(), rid, "two");
                             }
                         } else if (type == QStringLiteral("turn.completed")) {
                             ++terminals;
                         }
                     });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminals == 1; }, 5000));
    CHECK(client->setContext(sid, QString()).is_ok());
    CHECK(client->submit(sid, "{\"text\":\"again\"}").is_ok());
    CHECK(waitFor([&]() { return terminals == 2; }, 5000));
    CHECK(first_has_context);
    CHECK(!second_has_context);
    CHECK(client->setContext(9999, QStringLiteral("x")).code == AXIOM_ERROR_NOT_FOUND);
}

int main(int argc, char** argv) {
    QCoreApplication app(argc, argv);
    testReadActionRunsWithoutApproval();
    testWriteDeniedWhenApprovalDisabled();
    runInteractiveWrite(false);
    runInteractiveWrite(true);
    testSetContext();
    std::printf("qt_action_test ok\n");
    return 0;
}
