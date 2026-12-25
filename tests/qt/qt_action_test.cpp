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

static void testHookRegistrationAndApprovalViaHookRequested() {
    auto client = makeClient();
    CHECK(client->registerHook(QStringLiteral("{\"kind\":\"before_iteration\"}")).code
          == AXIOM_ERROR_INVALID_ARGUMENT);
    auto prompt_hook = client->registerHook(QStringLiteral("{\"kind\":\"prompt_source\"}"));
    CHECK(prompt_hook.is_ok());
    CHECK(*prompt_hook > 0);
    const quint64 sid = createSession(
        client.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[]}}");
    bool terminal = false;
    bool responded = false;
    bool has_system = false;
    int requests = 0;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("hook.request")) {
                             CHECK(data.value(QStringLiteral("kind")).toString()
                                   == QStringLiteral("prompt_source"));
                             CHECK(data.value(QStringLiteral("hook_id")).toDouble()
                                   == static_cast<double>(*prompt_hook));
                             QJsonObject text_part;
                             text_part.insert(QStringLiteral("type"), QStringLiteral("text"));
                             text_part.insert(QStringLiteral("text"), QStringLiteral("QT-HOOK-SYS"));
                             QJsonArray content;
                             content.append(text_part);
                             QJsonObject message;
                             message.insert(QStringLiteral("role"), QStringLiteral("system"));
                             message.insert(QStringLiteral("content"), content);
                             message.insert(QStringLiteral("tool_calls"), QJsonArray{});
                             QJsonArray fragments;
                             fragments.append(message);
                             QJsonObject result;
                             result.insert(QStringLiteral("fragments"), fragments);
                             QJsonObject response;
                             response.insert(QStringLiteral("result"), result);
                             const quint64 request_id = static_cast<quint64>(
                                 data.value(QStringLiteral("request_id")).toDouble());
                             CHECK(client->respondHook(request_id, response).is_ok());
                             CHECK(client->respondHook(request_id, response).code
                                   == AXIOM_ERROR_NOT_FOUND);
                             responded = true;
                         } else if (type == QStringLiteral("provider.request")) {
                             has_system = hasSystemMessage(event_obj, QStringLiteral("QT-HOOK-SYS"));
                             const quint64 rid = static_cast<quint64>(
                                 data.value(QStringLiteral("request_id")).toDouble());
                             ++requests;
                             sendText(client.get(), rid, "hooked");
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal = true;
                         }
                     });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal; }, 5000));
    CHECK(responded);
    CHECK(has_system);
    CHECK(requests == 1);
    CHECK(client->unregisterHook(*prompt_hook).is_ok());
    CHECK(client->unregisterHook(*prompt_hook).code == AXIOM_ERROR_NOT_FOUND);

    // Approval-gated action answered through hookRequested/respondHook instead of the alias path.
    auto client2 = makeClient();
    client2->setInteractiveApproval(true);
    std::atomic<int> handler_calls{0};
    CHECK(client2->registerAction(
                     kWriteSpec, AxiomClient::ActionRisk::Write, QStringLiteral("Write tool"),
                     [&](const QJsonObject& args) -> QJsonValue {
                         handler_calls.fetch_add(1);
                         return args.value(QStringLiteral("text"));
                     })
              .is_ok());
    const quint64 sid2 = createSession(
        client2.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[\"write_tool\"]}}");
    std::vector<QJsonObject> completed;
    bool terminal2 = false;
    int requests2 = 0;
    bool saw_hook = false;
    QObject::connect(client2.get(), &AxiomClient::event, client2.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid = static_cast<quint64>(
                                 data.value(QStringLiteral("request_id")).toDouble());
                             if (++requests2 == 1) {
                                 sendToolCall(client2.get(), rid, "call_1", "write_tool",
                                              "{\"text\":\"W\"}");
                             } else {
                                 sendText(client2.get(), rid, "recovered");
                             }
                         } else if (type == QStringLiteral("tool.completed")) {
                             completed.push_back(data);
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal2 = true;
                         }
                     });
    QObject::connect(client2.get(), &AxiomClient::hookRequested, client2.get(),
                     [&](quint64 request_id, const QString& kind, const QJsonObject& payload) {
                         if (kind != QStringLiteral("on_tool_call")) return;
                         CHECK(payload.value(QStringLiteral("approval")).toObject()
                                   .value(QStringLiteral("risk")).toString()
                               == QStringLiteral("write"));
                         QJsonObject error;
                         error.insert(QStringLiteral("code"), QStringLiteral("permission_denied"));
                         error.insert(QStringLiteral("message"), QStringLiteral("denied by user"));
                         QJsonObject output;
                         output.insert(QStringLiteral("is_error"), true);
                         output.insert(QStringLiteral("error"), error);
                         QJsonObject result;
                         result.insert(QStringLiteral("output"), output);
                         QJsonObject response;
                         response.insert(QStringLiteral("result"), result);
                         CHECK(client2->respondHook(request_id, response).is_ok());
                         saw_hook = true;
                     });
    client2->subscribe(sid2, 0);
    CHECK(client2->submit(sid2, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal2; }, 5000));
    CHECK(saw_hook);
    CHECK(handler_calls.load() == 0);
    CHECK(completed.size() == 1);
    CHECK(completed[0].value(QStringLiteral("is_error")).toBool() == true);
    CHECK(completed[0].value(QStringLiteral("error")).toObject()
              .value(QStringLiteral("message")).toString()
          == QStringLiteral("denied by user"));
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

static void testRestoreSessionAndListInfo() {
    auto client = makeClient();
    const char* profile = "{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[]}";
    const std::string config = std::string("{\"profile\":") + profile + "}";
    const quint64 sid = createSession(client.get(), config.c_str());
    bool terminal = false;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid = static_cast<quint64>(
                                 event_obj.value(QStringLiteral("data"))
                                     .toObject()
                                     .value(QStringLiteral("request_id"))
                                     .toDouble());
                             sendText(client.get(), rid, "restored-text");
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal = true;
                         }
                     });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal; }, 5000));
    auto exported = client->exportMessages(sid);
    CHECK(exported.is_ok());
    CHECK(exported->find("restored-text") != std::string::npos);
    const std::string exported_json = *exported;
    client.reset();

    auto restored_client = makeClient();
    const std::string restore_json = "{\"session_id\":" + std::to_string(sid) +
                                     ",\"profile\":" + profile +
                                     ",\"messages\":" + exported_json + "}";
    auto restored = restored_client->restoreSession(restore_json);
    CHECK(restored.is_ok());
    CHECK(*restored == sid);
    CHECK(restored_client->restoreSession(restore_json).code == AXIOM_ERROR_INVALID_STATE);
    auto restored_messages = restored_client->exportMessages(sid);
    CHECK(restored_messages.is_ok());
    CHECK(*restored_messages == exported_json);
    auto infos = restored_client->listSessionsInfo();
    CHECK(infos.is_ok());
    CHECK(infos->find("\"session_id\":" + std::to_string(sid)) != std::string::npos);
    CHECK(infos->find("\"provider_id\":\"script\"") != std::string::npos);
    CHECK(infos->find("\"model\":\"fixture\"") != std::string::npos);
    // restoreSession does not start a stream worker; the host subscribes explicitly.
    bool saw_created = false;
    QObject::connect(restored_client.get(), &AxiomClient::event, restored_client.get(),
                     [&](const QJsonObject& event_obj) {
                         if (event_obj.value(QStringLiteral("type")).toString()
                             == QStringLiteral("session.created")) {
                             saw_created = true;
                         }
                     });
    restored_client->subscribe(sid, 0);
    CHECK(waitFor([&]() { return saw_created; }, 3000));
}

static void testToolProgressAndCancelInvocation() {
    auto client = makeClient();
    const std::string echo_spec =
        "{\"name\":\"echo\",\"description\":\"Echo\",\"parameters\":{\"type\":\"object\","
        "\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}}";
    CHECK(client->registerHostTool(echo_spec).is_ok());
    const quint64 sid = createSession(
        client.get(),
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[\"echo\"]}}");
    int requests = 0;
    bool terminal = false;
    quint64 invocation_id = 0;
    std::vector<QString> order;
    std::vector<QJsonObject> tool_completed;
    QObject::connect(client.get(), &AxiomClient::event, client.get(),
                     [&](const QJsonObject& event_obj) {
                         const QString type = event_obj.value(QStringLiteral("type")).toString();
                         const QJsonObject data = event_obj.value(QStringLiteral("data")).toObject();
                         if (type == QStringLiteral("provider.request")) {
                             const quint64 rid = static_cast<quint64>(
                                 data.value(QStringLiteral("request_id")).toDouble());
                             if (++requests == 1) {
                                 sendToolCall(client.get(), rid, "call_1", "echo",
                                              "{\"text\":\"A\"}");
                             } else {
                                 sendText(client.get(), rid, "done");
                             }
                         } else if (type == QStringLiteral("tool.progress")) {
                             if (data.value(QStringLiteral("invocation_id")).toDouble()
                                 == static_cast<double>(invocation_id)) {
                                 order.push_back(QStringLiteral("progress"));
                                 CHECK(data.value(QStringLiteral("delta")).toString()
                                       == QStringLiteral("halfway"));
                             }
                         } else if (type == QStringLiteral("tool.completed")) {
                             if (data.value(QStringLiteral("invocation_id")).toDouble()
                                 == static_cast<double>(invocation_id)) {
                                 order.push_back(QStringLiteral("completed"));
                                 tool_completed.push_back(data);
                             }
                         } else if (type == QStringLiteral("turn.completed")) {
                             terminal = true;
                         }
                     });
    QObject::connect(client.get(), &AxiomClient::toolRequested, client.get(),
                     [&](quint64 invocation, const QString& name, const QJsonObject&) {
                         CHECK(name == QStringLiteral("echo"));
                         invocation_id = invocation;
                         CHECK(client->toolProgress(invocation, QStringLiteral("halfway")));
                         CHECK(!client->toolProgress(999999, QStringLiteral("x")));
                         CHECK(client->cancelInvocation(sid, invocation).is_ok());
                         CHECK(client->cancelInvocation(sid, 999999).code
                               == AXIOM_ERROR_NOT_FOUND);
                         CHECK(!client->toolProgress(invocation, QStringLiteral("late")));
                     });
    client->subscribe(sid, 0);
    CHECK(client->submit(sid, "{\"text\":\"go\"}").is_ok());
    CHECK(waitFor([&]() { return terminal; }, 5000));
    CHECK(invocation_id != 0);
    CHECK(requests == 2);
    CHECK(tool_completed.size() == 1);
    CHECK(tool_completed[0].value(QStringLiteral("is_error")).toBool() == true);
    const QJsonObject error = tool_completed[0].value(QStringLiteral("error")).toObject();
    CHECK(error.value(QStringLiteral("code")).toString() == QStringLiteral("cancelled"));
    CHECK(order.size() == 2);
    CHECK(order[0] == QStringLiteral("progress"));
    CHECK(order[1] == QStringLiteral("completed"));
    CHECK(!client->completeTool(invocation_id, QJsonObject{}));
}

int main(int argc, char** argv) {
    QCoreApplication app(argc, argv);
    testReadActionRunsWithoutApproval();
    testWriteDeniedWhenApprovalDisabled();
    runInteractiveWrite(false);
    runInteractiveWrite(true);
    testHookRegistrationAndApprovalViaHookRequested();
    testSetContext();
    testRestoreSessionAndListInfo();
    testToolProgressAndCancelInvocation();
    std::printf("qt_action_test ok\n");
    return 0;
}
