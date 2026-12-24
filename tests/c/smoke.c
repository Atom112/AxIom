/*
 * C11 end-to-end smoke test for the AxIom C ABI.
 * Runs the minimal bridge + host tool loop, then verifies events, history, and memory pairing.
 */
#include "axiom/axiom.h"
#include "cJSON.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            exit(1);                                                             \
        }                                                                        \
    } while (0)

typedef struct {
    axiom_stream_t *stream;
    cJSON **items;
    int len;
    int pos;
} Pump;

static void pump_init(Pump *pump, axiom_stream_t *stream) {
    memset(pump, 0, sizeof(*pump));
    pump->stream = stream;
}

static void pump_clear(Pump *pump) {
    if (pump->items) {
        for (int i = 0; i < pump->len; i++) {
            cJSON_Delete(pump->items[i]);
        }
        free(pump->items);
        pump->items = NULL;
    }
    pump->len = 0;
    pump->pos = 0;
}

static cJSON *pump_next(Pump *pump, uint32_t timeout_ms) {
    if (pump->pos < pump->len) {
        return pump->items[pump->pos++];
    }
    pump_clear(pump);
    char *out = NULL;
    int32_t code = axiom_stream_poll(pump->stream, timeout_ms, &out);
    CHECK(code == AXIOM_OK);
    CHECK(out != NULL);
    cJSON *array = cJSON_Parse(out);
    axiom_events_free(out);
    CHECK(array != NULL && cJSON_IsArray(array));
    int count = cJSON_GetArraySize(array);
    CHECK(count >= 1 && count <= 64);
    pump->items = (cJSON **)calloc((size_t)count, sizeof(cJSON *));
    CHECK(pump->items != NULL);
    pump->len = count;
    pump->pos = 0;
    for (int i = 0; i < count; i++) {
        pump->items[i] = cJSON_Duplicate(cJSON_GetArrayItem(array, i), 1);
        CHECK(pump->items[i] != NULL);
    }
    cJSON_Delete(array);
    return pump->items[pump->pos++];
}

static void check_last_error_code(const char *code) {
    const char *raw = axiom_last_error(NULL);
    CHECK(raw != NULL);
    cJSON *parsed = cJSON_Parse(raw);
    CHECK(parsed != NULL);
    cJSON *value = cJSON_GetObjectItemCaseSensitive(parsed, "code");
    CHECK(cJSON_IsString(value) && strcmp(value->valuestring, code) == 0);
    cJSON_Delete(parsed);
}

static const char *json_str(const cJSON *parent, const char *key) {
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(parent, key);
    CHECK(cJSON_IsString(item));
    return item->valuestring;
}

static uint64_t json_u64(const cJSON *parent, const char *key) {
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(parent, key);
    CHECK(cJSON_IsNumber(item));
    CHECK(item->valuedouble >= 0);
    return (uint64_t)item->valuedouble;
}

static void emit(axiom_runtime_t *rt, uint64_t request_id, const char *chunk) {
    CHECK(axiom_provider_emit(rt, request_id, chunk) == AXIOM_OK);
}

int main(void) {
    CHECK(axiom_abi_version() == 1);
    CHECK(strcmp(axiom_version(), "0.0.1") == 0);

    axiom_runtime_t *rt = axiom_runtime_create("{}");
    CHECK(rt != NULL);

    CHECK(axiom_provider_register_bridge(rt, "{\"id\":\"script\"}") == AXIOM_OK);
    CHECK(axiom_provider_register_bridge(rt, "{\"id\":\"script\"}") == AXIOM_ERROR_INVALID_ARGUMENT);
    check_last_error_code("invalid_argument");

    const char *echo_spec =
        "{\"name\":\"echo\",\"description\":\"Echo\","
        "\"parameters\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},"
        "\"required\":[\"text\"],\"additionalProperties\":false}}";
    CHECK(axiom_tool_register(rt, echo_spec) == AXIOM_OK);
    CHECK(axiom_tool_register(rt, echo_spec) == AXIOM_ERROR_INVALID_ARGUMENT);
    CHECK(axiom_tool_complete(rt, 9999, "{\"is_error\":false,\"result\":1}") == AXIOM_ERROR_NOT_FOUND);

    const char *session_cfg =
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[\"echo\"]}}";
    uint64_t sid = 0;
    CHECK(axiom_session_create(rt, session_cfg, &sid) == AXIOM_OK);
    CHECK(sid == 1);
    axiom_stream_t *stream = axiom_session_subscribe(rt, sid, 0);
    CHECK(stream != NULL);

    Pump pump;
    pump_init(&pump, stream);
    cJSON *ev = pump_next(&pump, 1000);
    CHECK(strcmp(json_str(ev, "type"), "session.created") == 0);
    CHECK(json_u64(ev, "seq") == 1);
    CHECK(cJSON_IsNull(cJSON_GetObjectItemCaseSensitive(ev, "turn_id")));
    pump_clear(&pump);

    /* Non-blocking poll timeout: no more events yet. */
    char *timeout_out = (char *)0x1;
    int32_t timeout_code = axiom_stream_poll(stream, 0, &timeout_out);
    CHECK(timeout_code == AXIOM_POLL_TIMEOUT);
    CHECK(timeout_out == NULL);

    uint64_t turn_id = 0;
    CHECK(axiom_session_submit(rt, sid, "{\"text\":\"回显 AxIom\"}", &turn_id) == AXIOM_OK);
    CHECK(turn_id == 1);
    uint64_t second_turn = 0;
    CHECK(axiom_session_submit(rt, sid, "{\"text\":\"busy\"}", &second_turn) == AXIOM_ERROR_SESSION_BUSY);
    CHECK(second_turn == 0);
    check_last_error_code("session_busy");

    const char *expected_types[12] = {
        "session.created", "turn.started", "iteration.started", "provider.request",
        "message.completed", "tool.invocation_requested", "tool.completed", "iteration.started",
        "provider.request", "text.delta", "message.completed", "turn.completed"};
    int type_index = 1; /* session.created was consumed above */
    int provider_requests = 0;
    uint64_t invocation_id = 0;
    int terminals = 0;
    cJSON *completed_event = NULL;

    while (terminals == 0) {
        ev = pump_next(&pump, 5000);
        const char *type = json_str(ev, "type");
        CHECK(type_index < 12);
        CHECK(strcmp(expected_types[type_index], type) == 0);
        type_index++;
        cJSON *data = cJSON_GetObjectItemCaseSensitive(ev, "data");
        CHECK(cJSON_IsObject(data));
        if (strcmp(type, "provider.request") == 0) {
            provider_requests++;
            uint64_t rid = json_u64(data, "request_id");
            if (provider_requests == 1) {
                /* First request carries the non-ASCII user input. */
                cJSON *request = cJSON_GetObjectItemCaseSensitive(data, "request");
                cJSON *messages = cJSON_GetObjectItemCaseSensitive(request, "messages");
                cJSON *first = cJSON_GetArrayItem(messages, 0);
                cJSON *content = cJSON_GetObjectItemCaseSensitive(first, "content");
                CHECK(strcmp(json_str(cJSON_GetArrayItem(content, 0), "text"), "回显 AxIom") == 0);
                CHECK(json_u64(data, "request_id") == 1);
                emit(rt, rid,
                     "{\"type\":\"tool_call_delta\",\"index\":0,\"id\":\"call_1\","
                     "\"name\":\"echo\",\"arguments_delta\":\"{\\\"text\\\":\"}");
                emit(rt, rid,
                     "{\"type\":\"tool_call_delta\",\"index\":0,"
                     "\"arguments_delta\":\"\\\"AxIom\\\"}\"}");
                emit(rt, rid, "{\"type\":\"usage\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}");
                emit(rt, rid, "{\"type\":\"finish\",\"reason\":\"tool_calls\"}");
                CHECK(axiom_provider_complete(rt, rid, NULL) == AXIOM_OK);
                CHECK(axiom_provider_complete(rt, rid, NULL) == AXIOM_ERROR_NOT_FOUND);
            } else {
                /* Second request contains the paired tool result. */
                cJSON *request = cJSON_GetObjectItemCaseSensitive(data, "request");
                cJSON *messages = cJSON_GetObjectItemCaseSensitive(request, "messages");
                CHECK(cJSON_GetArraySize(messages) == 3);
                cJSON *tool_msg = cJSON_GetArrayItem(messages, 2);
                CHECK(strcmp(json_str(tool_msg, "role"), "tool") == 0);
                CHECK(strcmp(json_str(tool_msg, "tool_call_id"), "call_1") == 0);
                emit(rt, rid, "{\"type\":\"text_delta\",\"delta\":\"AxIom\"}");
                emit(rt, rid, "{\"type\":\"usage\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}");
                emit(rt, rid, "{\"type\":\"finish\",\"reason\":\"stop\"}");
                CHECK(axiom_provider_complete(rt, rid, NULL) == AXIOM_OK);
            }
        } else if (strcmp(type, "tool.invocation_requested") == 0) {
            invocation_id = json_u64(data, "invocation_id");
            CHECK(invocation_id == 1);
            CHECK(strcmp(json_str(data, "tool_call_id"), "call_1") == 0);
            CHECK(strcmp(json_str(data, "tool_name"), "echo") == 0);
            CHECK(axiom_tool_complete(rt, invocation_id, "{\"is_error\":false,\"result\":\"AxIom\"}") == AXIOM_OK);
            CHECK(axiom_tool_complete(rt, invocation_id, "{\"is_error\":false,\"result\":\"late\"}") == AXIOM_ERROR_NOT_FOUND);
        } else if (strcmp(type, "turn.completed") == 0) {
            terminals++;
            completed_event = cJSON_Duplicate(ev, 1);
            CHECK(completed_event != NULL);
        } else if (strcmp(type, "turn.failed") == 0 || strcmp(type, "turn.cancelled") == 0) {
            CHECK(0 && "unexpected turn terminal");
        }
        if (strcmp(type, "provider.request") == 0 || strcmp(type, "tool.invocation_requested") == 0 ||
            strcmp(type, "text.delta") == 0) {
            /* keep event for later checks only where needed */
        } else {
            /* ownership is transferred to the pump for error cleanup */
        }
    }
    CHECK(type_index == 12);
    CHECK(provider_requests == 2);
    CHECK(terminals == 1);
    CHECK(strcmp(json_str(cJSON_GetObjectItemCaseSensitive(completed_event, "data"), "reason"), "complete") == 0);
    cJSON *completed_data = cJSON_GetObjectItemCaseSensitive(completed_event, "data");
    cJSON *final_message = cJSON_GetObjectItemCaseSensitive(completed_data, "final_message");
    cJSON *final_content = cJSON_GetObjectItemCaseSensitive(final_message, "content");
    CHECK(strcmp(json_str(cJSON_GetArrayItem(final_content, 0), "text"), "AxIom") == 0);
    cJSON *usage = cJSON_GetObjectItemCaseSensitive(completed_data, "usage");
    CHECK(json_u64(usage, "input_tokens") == 8);
    CHECK(json_u64(usage, "output_tokens") == 3);
    cJSON_Delete(completed_event);
    pump_clear(&pump);

    /* No duplicate terminal and timeout returns NULL output. */
    timeout_out = (char *)0x1;
    timeout_code = axiom_stream_poll(stream, 50, &timeout_out);
    CHECK(timeout_code == AXIOM_POLL_TIMEOUT);
    CHECK(timeout_out == NULL);

    /* Export history. */
    char *messages_json = NULL;
    CHECK(axiom_session_export_messages(rt, sid, &messages_json) == AXIOM_OK);
    CHECK(messages_json != NULL);
    cJSON *messages = cJSON_Parse(messages_json);
    axiom_string_free(messages_json);
    CHECK(messages != NULL && cJSON_IsArray(messages));
    CHECK(cJSON_GetArraySize(messages) == 4);
    const char *roles[4] = {"user", "assistant", "tool", "assistant"};
    for (int i = 0; i < 4; i++) {
        CHECK(strcmp(json_str(cJSON_GetArrayItem(messages, i), "role"), roles[i]) == 0);
    }
    cJSON *first_message = cJSON_GetArrayItem(messages, 0);
    cJSON *first_content = cJSON_GetObjectItemCaseSensitive(first_message, "content");
    CHECK(strcmp(json_str(cJSON_GetArrayItem(first_content, 0), "text"), "回显 AxIom") == 0);
    cJSON *last_message = cJSON_GetArrayItem(messages, 3);
    cJSON *last_content = cJSON_GetObjectItemCaseSensitive(last_message, "content");
    CHECK(strcmp(json_str(cJSON_GetArrayItem(last_content, 0), "text"), "AxIom") == 0);
    CHECK(strcmp(json_str(cJSON_GetArrayItem(messages, 2), "tool_call_id"), "call_1") == 0);
    cJSON_Delete(messages);

    /* Session list. */
    char *list_json = NULL;
    CHECK(axiom_session_list(rt, &list_json) == AXIOM_OK);
    cJSON *list = cJSON_Parse(list_json);
    axiom_string_free(list_json);
    CHECK(list != NULL && cJSON_IsArray(list));
    CHECK(cJSON_GetArraySize(list) == 1);
    CHECK(cJSON_IsNumber(cJSON_GetArrayItem(list, 0)));
    CHECK((uint64_t)cJSON_GetArrayItem(list, 0)->valuedouble == sid);
    cJSON_Delete(list);

    /* Error surface. */
    CHECK(axiom_tool_complete(rt, invocation_id, "{\"is_error\":false,\"result\":1,\"error\":{\"code\":\"internal\",\"message\":\"x\"}}") == AXIOM_ERROR_INVALID_ARGUMENT);
    check_last_error_code("invalid_argument");

    /* Minimal host hook path: register prompt_source, answer hook.request, complete the turn. */
    uint64_t hook_id = 0;
    CHECK(axiom_hook_register(rt, "{\"kind\":\"prompt_source\"}", &hook_id) == AXIOM_OK);
    CHECK(hook_id > 0);
    uint64_t rejected_hook = 999;
    CHECK(axiom_hook_register(rt, "{\"kind\":\"before_iteration\"}", &rejected_hook) == AXIOM_ERROR_INVALID_ARGUMENT);
    CHECK(rejected_hook == 0);
    check_last_error_code("invalid_argument");
    const char *hook_session_cfg =
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[]}}";
    uint64_t hook_sid = 0;
    CHECK(axiom_session_create(rt, hook_session_cfg, &hook_sid) == AXIOM_OK);
    axiom_stream_t *hook_stream = axiom_session_subscribe(rt, hook_sid, 0);
    CHECK(hook_stream != NULL);
    Pump hook_pump;
    pump_init(&hook_pump, hook_stream);
    ev = pump_next(&hook_pump, 1000);
    CHECK(strcmp(json_str(ev, "type"), "session.created") == 0);
    uint64_t hook_turn = 0;
    CHECK(axiom_session_submit(rt, hook_sid, "{\"text\":\"hook\"}", &hook_turn) == AXIOM_OK);
    ev = pump_next(&hook_pump, 1000);
    CHECK(strcmp(json_str(ev, "type"), "turn.started") == 0);
    ev = pump_next(&hook_pump, 1000);
    CHECK(strcmp(json_str(ev, "type"), "hook.request") == 0);
    cJSON *hook_data = cJSON_GetObjectItemCaseSensitive(ev, "data");
    CHECK(strcmp(json_str(hook_data, "kind"), "prompt_source") == 0);
    CHECK(json_u64(hook_data, "hook_id") == hook_id);
    uint64_t hook_request_id = json_u64(hook_data, "request_id");
    const char *good_fragments =
        "{\"result\":{\"fragments\":[{\"role\":\"system\",\"content\":[{\"type\":\"text\","
        "\"text\":\"C-HOOK-SYS\"}],\"tool_calls\":[]}]}}";
    CHECK(axiom_hook_respond(rt, hook_request_id,
                             "{\"result\":{\"fragments\":\"bad\"}}") == AXIOM_ERROR_INVALID_ARGUMENT);
    CHECK(axiom_hook_respond(rt, hook_request_id, good_fragments) == AXIOM_OK);
    CHECK(axiom_hook_respond(rt, hook_request_id, good_fragments) == AXIOM_ERROR_NOT_FOUND);
    ev = pump_next(&hook_pump, 1000);
    CHECK(strcmp(json_str(ev, "type"), "iteration.started") == 0);
    ev = pump_next(&hook_pump, 1000);
    CHECK(strcmp(json_str(ev, "type"), "provider.request") == 0);
    cJSON *hook_provider_data = cJSON_GetObjectItemCaseSensitive(ev, "data");
    uint64_t hook_rid = json_u64(hook_provider_data, "request_id");
    {
        cJSON *request = cJSON_GetObjectItemCaseSensitive(hook_provider_data, "request");
        cJSON *messages_arr = cJSON_GetObjectItemCaseSensitive(request, "messages");
        cJSON *first_msg = cJSON_GetArrayItem(messages_arr, 0);
        CHECK(strcmp(json_str(first_msg, "role"), "system") == 0);
        cJSON *content = cJSON_GetObjectItemCaseSensitive(first_msg, "content");
        CHECK(strcmp(json_str(cJSON_GetArrayItem(content, 0), "text"), "C-HOOK-SYS") == 0);
    }
    emit(rt, hook_rid, "{\"type\":\"text_delta\",\"delta\":\"hooked\"}");
    emit(rt, hook_rid, "{\"type\":\"finish\",\"reason\":\"stop\"}");
    CHECK(axiom_provider_complete(rt, hook_rid, NULL) == AXIOM_OK);
    int hook_terminals = 0;
    while (hook_terminals == 0) {
        ev = pump_next(&hook_pump, 5000);
        const char *type = json_str(ev, "type");
        if (strcmp(type, "turn.completed") == 0) {
            hook_terminals++;
        } else if (strcmp(type, "turn.failed") == 0 || strcmp(type, "turn.cancelled") == 0) {
            CHECK(0 && "unexpected hook turn terminal");
        }
    }
    CHECK(axiom_hook_unregister(rt, hook_id) == AXIOM_OK);
    CHECK(axiom_hook_unregister(rt, hook_id) == AXIOM_ERROR_NOT_FOUND);
    pump_clear(&hook_pump);
    axiom_stream_close(hook_stream);
    CHECK(axiom_session_delete(rt, hook_sid) == AXIOM_OK);

    axiom_stream_close(stream);
    CHECK(axiom_session_delete(rt, sid) == AXIOM_OK);
    CHECK(axiom_session_delete(rt, sid) == AXIOM_ERROR_NOT_FOUND);
    axiom_runtime_free(rt);
    /* Free functions accept NULL. */
    axiom_string_free(NULL);
    axiom_events_free(NULL);
    axiom_stream_close(NULL);
    axiom_runtime_free(NULL);

    printf("AxIom C smoke ok\n");
    return 0;
}
