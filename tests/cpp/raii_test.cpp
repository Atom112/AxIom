// C++ RAII wrapper tests: move-only ownership, error copying, timeouts, and cleanup.
#include "axiom/axiom.hpp"

#include <cstdio>
#include <cstdlib>
#include <string>
#include <utility>

#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            std::fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            std::exit(1);                                                        \
        }                                                                        \
    } while (0)

int main() {
    CHECK(axiom_abi_version() == 1);
    // Invalid config creates failure with non-empty copied error string.
    {
        auto bad = axiom::Runtime::create("{not json");
        CHECK(!bad.is_ok());
        CHECK(bad.code == AXIOM_ERROR_INVALID_ARGUMENT);
        CHECK(!bad.error.empty());
    }
    auto rt_result = axiom::Runtime::create("{}");
    CHECK(rt_result.is_ok());
    axiom::Runtime runtime = std::move(*rt_result);
    CHECK(runtime.provider_register_bridge("{\"id\":\"script\"}").is_ok());
    auto sid_result = runtime.session_create(
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[]}}");
    CHECK(sid_result.is_ok());
    const uint64_t sid = *sid_result;
    auto session_result = runtime.session(sid);
    CHECK(session_result.is_ok());
    axiom::Session session = *session_result;
    CHECK(session.id() == sid);
    auto stream_result = session.subscribe(0);
    CHECK(stream_result.is_ok());
    axiom::EventStream stream = std::move(*stream_result);
    auto first = stream.poll(1000);
    CHECK(first.is_ok());
    CHECK(first->find("session.created") != std::string::npos);
    // Session context can be set and cleared without starting a turn.
    CHECK(session.set_context("APP-STATE").is_ok());
    CHECK(session.clear_context().is_ok());
    axiom::Session empty_session;
    CHECK(empty_session.set_context("x").code == AXIOM_ERROR_INVALID_STATE);
    CHECK(empty_session.clear_context().code == AXIOM_ERROR_INVALID_STATE);
    CHECK(empty_session.cancel_invocation(1).code == AXIOM_ERROR_INVALID_STATE);
    // New invocation progress/cancel wrappers surface backend errors (unknown invocation).
    auto unknown_progress = runtime.tool_progress(12345, "step");
    CHECK(unknown_progress.code == AXIOM_ERROR_NOT_FOUND);
    CHECK(runtime.session_cancel_invocation(sid, 12345).code == AXIOM_ERROR_NOT_FOUND);
    CHECK(session.cancel_invocation(12345).code == AXIOM_ERROR_NOT_FOUND);
    // Timeout: code 1, no value, empty error.
    auto timeout = stream.poll(0);
    CHECK(timeout.code == AXIOM_POLL_TIMEOUT);
    CHECK(!timeout.value.has_value());
    CHECK(timeout.error.empty());

    // Move EventStream: source is closed, destination works.
    axiom::EventStream moved = std::move(stream);
    CHECK(stream.closed());
    CHECK(!moved.closed());
    // Invalid submit JSON produces invalid_argument with immediate error copy.
    auto bad_submit = session.submit("{bad");
    CHECK(!bad_submit.is_ok());
    CHECK(bad_submit.code == AXIOM_ERROR_INVALID_ARGUMENT);
    CHECK(!bad_submit.error.empty());
    // Unknown invocation returns not_found.
    auto unknown = runtime.tool_complete(12345, "{\"is_error\":false,\"result\":1}");
    CHECK(unknown.code == AXIOM_ERROR_NOT_FOUND);
    CHECK(!unknown.error.empty());

    // Destroying the local Runtime wrapper keeps the session/stream alive via shared ownership.
    runtime = axiom::Runtime{};
    CHECK(session.submit("{\"text\":\"   \"}").code == AXIOM_ERROR_INVALID_ARGUMENT);
    // Another runtime on the same store path is independent; submit text to this one.
    auto valid_submit = session.submit("{\"text\":\"hi\"}");
    CHECK(valid_submit.is_ok());
    // Cancel the submitted turn; drain to terminal or timeout.
    auto cancelled = session.cancel(*valid_submit);
    CHECK(cancelled.is_ok());
    bool saw_terminal = false;
    for (int i = 0; i < 100 && !saw_terminal; ++i) {
        auto batch = moved.poll(200);
        if (batch.code == AXIOM_POLL_TIMEOUT) {
            continue;
        }
        CHECK(batch.is_ok());
        if (batch->find("turn.cancelled") != std::string::npos ||
            batch->find("turn.completed") != std::string::npos ||
            batch->find("turn.failed") != std::string::npos) {
            saw_terminal = true;
        }
    }
    CHECK(saw_terminal);
    // Session handle survives runtime wrapper destruction and can still export.
    auto messages = session.export_messages();
    CHECK(messages.is_ok());
    moved.close();
    CHECK(moved.closed());
    moved.close(); // idempotent
    // Restore the exported session on a fresh runtime with its original ID.
    CHECK(messages.is_ok());
    const std::string exported = *messages;
    const std::string restore_json = "{\"session_id\":" + std::to_string(sid) +
                                     ",\"profile\":{\"provider_id\":\"script\","
                                     "\"model\":\"fixture\",\"tools\":[]},"
                                     "\"messages\":" +
                                     exported + "}";
    auto rt2_result = axiom::Runtime::create("{}");
    CHECK(rt2_result.is_ok());
    axiom::Runtime runtime2 = std::move(*rt2_result);
    CHECK(runtime2.provider_register_bridge("{\"id\":\"script\"}").is_ok());
    auto restored = runtime2.session_restore(restore_json);
    CHECK(restored.is_ok());
    CHECK(*restored == sid);
    auto duplicate = runtime2.restore_session(restore_json);
    CHECK(duplicate.code == AXIOM_ERROR_INVALID_STATE);
    auto restored_messages = runtime2.session(sid)->export_messages();
    CHECK(restored_messages.is_ok());
    CHECK(*restored_messages == exported);
    auto infos = runtime2.session_list_info();
    CHECK(infos.is_ok());
    const std::string sid_text = "\"session_id\":" + std::to_string(sid);
    CHECK(infos->find(sid_text) != std::string::npos);
    CHECK(infos->find("\"provider_id\":\"script\"") != std::string::npos);
    auto infos_alias = runtime2.list_session_infos();
    CHECK(infos_alias.is_ok());
    CHECK(*infos_alias == *infos);
    // Error-code mapper covers every stable wire code, including permission_denied (-9).
    {
        struct CodeCase { const char* json; int32_t expected; };
        const CodeCase cases[] = {
            {"{\"code\":\"invalid_argument\",\"message\":\"x\"}", AXIOM_ERROR_INVALID_ARGUMENT},
            {"{\"code\":\"invalid_state\",\"message\":\"x\"}", AXIOM_ERROR_INVALID_STATE},
            {"{\"code\":\"not_found\",\"message\":\"x\"}", AXIOM_ERROR_NOT_FOUND},
            {"{\"code\":\"session_busy\",\"message\":\"x\"}", AXIOM_ERROR_SESSION_BUSY},
            {"{\"code\":\"provider_error\",\"message\":\"x\"}", AXIOM_ERROR_PROVIDER_ERROR},
            {"{\"code\":\"cancelled\",\"message\":\"x\"}", AXIOM_ERROR_CANCELLED},
            {"{\"code\":\"internal\",\"message\":\"x\"}", AXIOM_ERROR_INTERNAL},
            {"{\"code\":\"abi_mismatch\",\"message\":\"x\"}", AXIOM_ERROR_ABI_MISMATCH},
            {"{\"code\":\"permission_denied\",\"message\":\"x\"}", AXIOM_ERROR_PERMISSION_DENIED},
        };
        for (const auto& c : cases) {
            CHECK(axiom::detail::code_from_error_json(c.json, AXIOM_ERROR_INTERNAL) == c.expected);
        }
        CHECK(axiom::detail::code_from_error_json("{\"code\":\"nope\",\"message\":\"x\"}", -42) == -42);
        CHECK(AXIOM_ERROR_PERMISSION_DENIED == -9);
    }
    // Hook and action wrappers surface backend validation and lifecycle rules.
    {
        auto bad_hook = runtime2.hook_register("{\"kind\":\"before_iteration\"}");
        CHECK(!bad_hook.is_ok());
        CHECK(bad_hook.code == AXIOM_ERROR_INVALID_ARGUMENT);
        auto prompt_hook = runtime2.hook_register("{\"kind\":\"prompt_source\"}");
        CHECK(prompt_hook.is_ok());
        CHECK(*prompt_hook > 0);
        auto removed = runtime2.hook_unregister(*prompt_hook);
        CHECK(removed.is_ok());
        CHECK(runtime2.hook_unregister(*prompt_hook).code == AXIOM_ERROR_NOT_FOUND);
        CHECK(runtime2.hook_respond(9999, "{\"result\":{}}").code == AXIOM_ERROR_NOT_FOUND);
        CHECK(runtime2.hook_respond(1, "{bad").code == AXIOM_ERROR_INVALID_ARGUMENT);
        auto bad_action = runtime2.action_register("{\"risk\":\"write\"}");
        CHECK(!bad_action.is_ok());
        CHECK(bad_action.code == AXIOM_ERROR_INVALID_ARGUMENT);
        const std::string action_json =
            "{\"tool\":{\"name\":\"note\",\"description\":\"Note\","
            "\"parameters\":{\"type\":\"object\"}},\"title\":\"Note\",\"risk\":\"write\"}";
        CHECK(runtime2.action_register(action_json).is_ok());
        CHECK(runtime2.action_register(action_json).code == AXIOM_ERROR_INVALID_ARGUMENT);
        CHECK(runtime2.action_unregister("note").is_ok());
        CHECK(runtime2.action_unregister("note").code == AXIOM_ERROR_NOT_FOUND);
    }
    // Destructor releases runtime when the last owner goes away.
    session = axiom::Session{};
    return 0;
}
