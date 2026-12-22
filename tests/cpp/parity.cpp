// Drives the shared contract vectors through the C++ RAII wrapper (public C ABI only)
// and writes normalized per-scenario results for cross-language parity.
#include "axiom/axiom.hpp"
#include "cJSON.h"

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

namespace fs = std::filesystem;

static void fail(const std::string& message) { throw std::runtime_error(message); }

static std::string read_file(const fs::path& path) {
    std::ifstream in(path, std::ios::binary);
    if (!in) fail("cannot read " + path.string());
    std::ostringstream ss;
    ss << in.rdbuf();
    return ss.str();
}

static std::string print_json(cJSON* value) {
    char* text = cJSON_PrintUnformatted(value);
    if (!text) fail("cJSON_PrintUnformatted failed");
    std::string out(text);
    cJSON_free(text);
    return out;
}

static cJSON* parse_json(const std::string& text) {
    cJSON* value = cJSON_Parse(text.c_str());
    if (!value) fail("invalid JSON: " + text.substr(0, 120));
    return value;
}

static const cJSON* obj(const cJSON* parent, const char* key) {
    return cJSON_GetObjectItemCaseSensitive(parent, key);
}

static const cJSON* need_obj(const cJSON* parent, const char* key) {
    const cJSON* v = obj(parent, key);
    if (!v) fail(std::string("missing object key ") + key);
    return v;
}

static std::string need_str(const cJSON* parent, const char* key) {
    const cJSON* v = obj(parent, key);
    if (!cJSON_IsString(v)) fail(std::string("missing string key ") + key);
    return std::string(v->valuestring);
}

static std::optional<std::string> opt_str(const cJSON* parent, const char* key) {
    const cJSON* v = obj(parent, key);
    if (cJSON_IsString(v)) return std::string(v->valuestring);
    return std::nullopt;
}

static uint64_t need_u64(const cJSON* parent, const char* key) {
    const cJSON* v = obj(parent, key);
    if (!cJSON_IsNumber(v) || v->valuedouble < 0) {
        fail(std::string("missing numeric key ") + key);
    }
    return static_cast<uint64_t>(v->valuedouble);
}

static bool is_terminal_type(const std::string& type) {
    return type == "turn.completed" || type == "turn.failed" || type == "turn.cancelled";
}

struct StreamState {
    axiom::EventStream stream;
};

struct Runner {
    axiom::Runtime runtime;
    std::map<std::string, std::unique_ptr<StreamState>> streams;
    std::map<std::string, uint64_t> alias_sessions;
    std::vector<std::string> alias_order;
    std::map<std::string, std::vector<cJSON*>> events;
    std::map<std::pair<std::string, std::string>, uint32_t> occurrences;
    std::set<std::string> terminal_seen;
    const cJSON* steps = nullptr;

    void add_stream(const std::string& alias, uint64_t session_id, uint64_t after_seq) {
        auto session = runtime.session(session_id);
        if (!session.is_ok()) fail("session handle failed: " + session.error);
        auto stream = session->subscribe(after_seq);
        if (!stream.is_ok()) fail("subscribe failed: " + stream.error);
        auto state = std::make_unique<StreamState>();
        state->stream = std::move(*stream);
        streams[alias] = std::move(state);
        alias_sessions[alias] = session_id;
        if (std::find(alias_order.begin(), alias_order.end(), alias) == alias_order.end()) {
            alias_order.push_back(alias);
        }
        events[alias];
    }

    void execute_action(const std::string& alias, const cJSON* event, const cJSON* action) {
        (void)alias;
        const std::string op = need_str(action, "op");
        const cJSON* value = obj(action, "value");
        const cJSON* data = need_obj(event, "data");
        const cJSON* envelope_session = obj(event, "session_id");
        if (op == "emit") {
            if (!value) fail("emit action missing value");
            const uint64_t request_id = need_u64(data, "request_id");
            const std::string chunk = print_json(const_cast<cJSON*>(value));
            const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(5);
            for (;;) {
                auto result = runtime.provider_emit(request_id, chunk);
                if (result.is_ok()) break;
                if (result.code == AXIOM_ERROR_INVALID_STATE &&
                    result.error.find("provider_queue_full") != std::string::npos) {
                    if (std::chrono::steady_clock::now() > deadline) fail("queue never recovered");
                    std::this_thread::sleep_for(std::chrono::milliseconds(1));
                    continue;
                }
                fail("provider_emit failed: " + result.error);
            }
        } else if (op == "complete") {
            const uint64_t request_id = need_u64(data, "request_id");
            std::optional<std::string> error;
            if (value && !cJSON_IsNull(value)) {
                error = print_json(const_cast<cJSON*>(value));
            }
            auto result = runtime.provider_complete(request_id, error);
            if (!result.is_ok()) fail("provider_complete failed: " + result.error);
        } else if (op == "resolve") {
            if (!value) fail("resolve action missing value");
            const uint64_t invocation_id = need_u64(data, "invocation_id");
            auto result = runtime.tool_complete(invocation_id, print_json(const_cast<cJSON*>(value)));
            if (!result.is_ok()) fail("tool_complete failed: " + result.error);
        } else if (op == "cancel") {
            if (!envelope_session || !cJSON_IsNumber(envelope_session)) {
                fail("cancel requires envelope session_id");
            }
            uint64_t turn_raw = 0;
            const cJSON* env_turn = obj(event, "turn_id");
            if (cJSON_IsNumber(env_turn)) {
                turn_raw = static_cast<uint64_t>(env_turn->valuedouble);
            } else {
                turn_raw = need_u64(data, "turn_id");
            }
            auto result = runtime.session_cancel(
                static_cast<uint64_t>(envelope_session->valuedouble), turn_raw);
            if (!result.is_ok()) fail("session_cancel failed: " + result.error);
        } else if (op == "subscribe") {
            if (!cJSON_IsString(value)) fail("subscribe value must be alias string");
            const std::string child_alias = value->valuestring;
            const uint64_t child_id = need_u64(data, "child_session_id");
            add_stream(child_alias, child_id, 0);
        } else {
            fail("unknown action op " + op);
        }
    }

    void handle_event(const std::string& alias, cJSON* event) {
        const std::string type = need_str(event, "type");
        events[alias].push_back(event);
        uint32_t& count = occurrences[{alias, type}];
        ++count;
        const cJSON* steps_array = cJSON_IsArray(steps) ? steps : nullptr;
        if (!steps_array) return;
        const int n = cJSON_GetArraySize(steps_array);
        for (int i = 0; i < n; ++i) {
            const cJSON* step = cJSON_GetArrayItem(steps_array, i);
            const cJSON* on = obj(step, "on");
            if (!on) continue;
            const cJSON* on_session = obj(on, "session");
            const cJSON* on_type = obj(on, "type");
            const cJSON* on_occ = obj(on, "occurrence");
            if (!cJSON_IsString(on_session) || alias != on_session->valuestring) continue;
            if (!cJSON_IsString(on_type) || type != on_type->valuestring) continue;
            if (!cJSON_IsNumber(on_occ) ||
                static_cast<uint32_t>(on_occ->valuedouble) != count) {
                continue;
            }
            const cJSON* actions = obj(step, "actions");
            if (!cJSON_IsArray(actions)) continue;
            const int m = cJSON_GetArraySize(actions);
            for (int j = 0; j < m; ++j) {
                execute_action(alias, event, cJSON_GetArrayItem(actions, j));
            }
        }
        if (is_terminal_type(type)) {
            terminal_seen.insert(alias);
        }
    }

    bool drain_stream(const std::string& alias, uint32_t timeout_ms, std::vector<std::pair<std::string, cJSON*>>& pending) {
        auto it = streams.find(alias);
        if (it == streams.end()) return false;
        auto result = it->second->stream.poll(timeout_ms);
        if (result.code == AXIOM_POLL_TIMEOUT) return false;
        if (!result.is_ok()) {
            if (terminal_seen.count(alias)) return false;
            fail("poll failed for stream " + alias + ": " + result.error);
        }
        cJSON* array = parse_json(*result);
        if (!cJSON_IsArray(array)) fail("poll result is not an array");
        const int count = cJSON_GetArraySize(array);
        for (int i = 0; i < count; ++i) {
            cJSON* event = cJSON_DetachItemFromArray(array, 0);
            pending.emplace_back(alias, event);
        }
        cJSON_Delete(array);
        return true;
    }

    bool done() const {
        for (const auto& alias : alias_order) {
            if (!terminal_seen.count(alias)) return false;
        }
        return true;
    }

    void run() {
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(20);
        while (!done()) {
            if (std::chrono::steady_clock::now() > deadline) fail("scenario timed out");
            std::vector<std::pair<std::string, cJSON*>> pending;
            const auto aliases = alias_order;
            for (const auto& alias : aliases) {
                drain_stream(alias, 0, pending);
            }
            if (pending.empty()) {
                for (const auto& alias : aliases) {
                    if (terminal_seen.count(alias)) continue;
                    if (drain_stream(alias, 20, pending)) break;
                }
            }
            for (auto& item : pending) {
                handle_event(item.first, item.second);
            }
            // Streams created during action processing are picked up on the next loop.
        }
    }

    ~Runner() {
        for (auto& kv : events) {
            for (cJSON* event : kv.second) cJSON_Delete(event);
        }
    }
};

struct IdMaps {
    std::map<uint64_t, uint64_t> session;
    std::map<uint64_t, uint64_t> turn;
    std::map<uint64_t, uint64_t> invocation;
    std::map<uint64_t, uint64_t> request;
};

static void collect_ids(const cJSON* value, std::set<uint64_t>& sessions, std::set<uint64_t>& turns,
                        std::set<uint64_t>& invocations, std::set<uint64_t>& requests) {
    if (cJSON_IsObject(value)) {
        for (const cJSON* child = value->child; child; child = child->next) {
            const std::string key = child->string ? child->string : "";
            if (cJSON_IsNumber(child) && child->valuedouble >= 0) {
                const uint64_t n = static_cast<uint64_t>(child->valuedouble);
                if (key == "session_id" || key == "parent_session_id" || key == "child_session_id") {
                    sessions.insert(n);
                } else if (key == "turn_id") {
                    turns.insert(n);
                } else if (key == "invocation_id") {
                    invocations.insert(n);
                } else if (key == "request_id") {
                    requests.insert(n);
                }
            }
            collect_ids(child, sessions, turns, invocations, requests);
        }
    } else if (cJSON_IsArray(value)) {
        const int n = cJSON_GetArraySize(value);
        for (int i = 0; i < n; ++i) {
            collect_ids(cJSON_GetArrayItem(value, i), sessions, turns, invocations, requests);
        }
    }
}

template <typename Map>
static std::map<uint64_t, uint64_t> build_map(const std::set<uint64_t>& values) {
    std::map<uint64_t, uint64_t> out;
    uint64_t next = 1;
    for (uint64_t v : values) out[v] = next++;
    return out;
}

static uint64_t map_lookup(const std::map<uint64_t, uint64_t>& map, uint64_t value) {
    auto it = map.find(value);
    return it == map.end() ? value : it->second;
}

static cJSON* normalize_value(const cJSON* value, const IdMaps& ids);

static cJSON* normalize_object(const cJSON* value, const IdMaps& ids) {
    cJSON* out = cJSON_CreateObject();
    for (const cJSON* child = value->child; child; child = child->next) {
        const std::string key = child->string ? child->string : "";
        cJSON* mapped = nullptr;
        if (key == "ts_ms") {
            mapped = cJSON_CreateNumber(0);
        } else if ((key == "session_id" || key == "parent_session_id" || key == "child_session_id") &&
                   cJSON_IsNumber(child)) {
            mapped = cJSON_CreateNumber(static_cast<double>(
                map_lookup(ids.session, static_cast<uint64_t>(child->valuedouble))));
        } else if (key == "turn_id" && cJSON_IsNumber(child)) {
            mapped = cJSON_CreateNumber(static_cast<double>(
                map_lookup(ids.turn, static_cast<uint64_t>(child->valuedouble))));
        } else if (key == "invocation_id" && cJSON_IsNumber(child)) {
            mapped = cJSON_CreateNumber(static_cast<double>(
                map_lookup(ids.invocation, static_cast<uint64_t>(child->valuedouble))));
        } else if (key == "request_id" && cJSON_IsNumber(child)) {
            mapped = cJSON_CreateNumber(static_cast<double>(
                map_lookup(ids.request, static_cast<uint64_t>(child->valuedouble))));
        } else {
            mapped = normalize_value(child, ids);
        }
        cJSON_AddItemToObject(out, key.c_str(), mapped);
    }
    return out;
}

static cJSON* normalize_value(const cJSON* value, const IdMaps& ids) {
    if (cJSON_IsObject(value)) return normalize_object(value, ids);
    if (cJSON_IsArray(value)) {
        cJSON* out = cJSON_CreateArray();
        const int n = cJSON_GetArraySize(value);
        for (int i = 0; i < n; ++i) {
            cJSON_AddItemToArray(out, normalize_value(cJSON_GetArrayItem(value, i), ids));
        }
        return out;
    }
    return cJSON_Duplicate(value, 1);
}

static bool compare_json(const cJSON* actual, const cJSON* expected) {
    return cJSON_Compare(actual, expected, 1) != 0;
}

static std::string scenario_name(const fs::path& path) {
    return path.stem().string();
}

static void run_scenario(const fs::path& scenario_path, const fs::path& out_dir) {
    const std::string name = scenario_name(scenario_path);
    cJSON* root = parse_json(read_file(scenario_path));
    struct Guard {
        cJSON* p;
        ~Guard() { cJSON_Delete(p); }
    } root_guard{root};

    const cJSON* runtime_cfg = obj(root, "runtime");
    std::string config_json = runtime_cfg ? print_json(const_cast<cJSON*>(runtime_cfg)) : "{}";
    auto rt_result = axiom::Runtime::create(config_json);
    if (!rt_result.is_ok()) fail("runtime create failed: " + rt_result.error);
    Runner runner;
    runner.runtime = std::move(*rt_result);
    auto bridge = runner.runtime.provider_register_bridge("{\"id\":\"script\"}");
    if (!bridge.is_ok()) fail("register bridge failed: " + bridge.error);
    const cJSON* tools = obj(root, "tools");
    if (cJSON_IsArray(tools)) {
        const int n = cJSON_GetArraySize(tools);
        for (int i = 0; i < n; ++i) {
            auto reg = runner.runtime.tool_register(
                print_json(cJSON_GetArrayItem(tools, i)));
            if (!reg.is_ok()) fail("register tool failed: " + reg.error);
        }
    }
    const cJSON* session_cfg = need_obj(root, "session");
    auto sid_result = runner.runtime.session_create(print_json(const_cast<cJSON*>(session_cfg)));
    if (!sid_result.is_ok()) fail("create session failed: " + sid_result.error);
    const uint64_t root_sid = *sid_result;
    runner.add_stream("root", root_sid, 0);
    const cJSON* input = need_obj(root, "input");
    auto submit = runner.runtime.session_submit(root_sid, print_json(const_cast<cJSON*>(input)));
    if (!submit.is_ok()) fail("submit failed: " + submit.error);
    runner.steps = obj(root, "steps");
    runner.run();

    // Export messages per alias.
    std::map<std::string, cJSON*> messages;
    for (const auto& alias : runner.alias_order) {
        auto exported = runner.runtime.session_export_messages(runner.alias_sessions[alias]);
        if (!exported.is_ok()) fail("export failed: " + exported.error);
        messages[alias] = parse_json(*exported);
    }
    struct MsgGuard {
        std::map<std::string, cJSON*>& m;
        ~MsgGuard() {
            for (auto& kv : m) cJSON_Delete(kv.second);
        }
    } msg_guard{messages};

    // Normalize IDs and timestamps.
    std::set<uint64_t> session_ids, turn_ids, invocation_ids, request_ids;
    for (const auto& alias : runner.alias_order) {
        for (const cJSON* event : runner.events[alias]) {
            collect_ids(event, session_ids, turn_ids, invocation_ids, request_ids);
        }
    }
    IdMaps maps{build_map<std::map<uint64_t, uint64_t>>(session_ids),
                build_map<std::map<uint64_t, uint64_t>>(turn_ids),
                build_map<std::map<uint64_t, uint64_t>>(invocation_ids),
                build_map<std::map<uint64_t, uint64_t>>(request_ids)};

    cJSON* out_root = cJSON_CreateObject();
    cJSON* out_events = cJSON_CreateObject();
    cJSON* out_messages = cJSON_CreateObject();
    cJSON_AddItemToObject(out_root, "events", out_events);
    cJSON_AddItemToObject(out_root, "messages", out_messages);

    const cJSON* expected_events = obj(root, "expected_events");
    const cJSON* expected_messages = obj(root, "expected_messages");

    for (const auto& alias : runner.alias_order) {
        cJSON* normalized_list = cJSON_CreateArray();
        cJSON_AddItemToObject(out_events, alias.c_str(), normalized_list);
        const cJSON* expected_list = expected_events ? obj(expected_events, alias.c_str()) : nullptr;
        size_t index = 0;
        for (const cJSON* event : runner.events[alias]) {
            cJSON* normalized = normalize_value(event, maps);
            const cJSON* expected_event = cJSON_IsArray(expected_list)
                ? cJSON_GetArrayItem(expected_list, static_cast<int>(index))
                : nullptr;
            if (!expected_event || !compare_json(normalized, expected_event)) {
                std::string actual_text = print_json(normalized);
                std::string expected_text = expected_event ? print_json(const_cast<cJSON*>(expected_event)) : "<missing>";
                cJSON_Delete(normalized);
                fail("scenario " + name + " event mismatch for " + alias + " seq index " +
                     std::to_string(index) + "\n  actual:   " + actual_text +
                     "\n  expected: " + expected_text);
            }
            cJSON_AddItemToArray(normalized_list, normalized);
            ++index;
        }
        if (cJSON_IsArray(expected_list) && cJSON_GetArraySize(expected_list) != static_cast<int>(index)) {
            fail("scenario " + name + " event count mismatch for " + alias);
        }
        cJSON* messages_copy = normalize_value(messages[alias], maps);
        cJSON_AddItemToObject(out_messages, alias.c_str(), messages_copy);
        const cJSON* expected_msg = expected_messages ? obj(expected_messages, alias.c_str()) : nullptr;
        if (!expected_msg || !compare_json(messages[alias], expected_msg)) {
            fail("scenario " + name + " exported messages mismatch for " + alias);
        }
    }
    if (expected_events) {
        for (const cJSON* child = expected_events->child; child; child = child->next) {
            if (!runner.alias_sessions.count(child->string ? child->string : "")) {
                cJSON_Delete(out_root);
                fail("scenario " + name + " missing expected session alias " +
                     std::string(child->string ? child->string : ""));
            }
        }
    }

    fs::create_directories(out_dir);
    const fs::path out_path = out_dir / (name + ".json");
    std::ofstream out(out_path, std::ios::binary);
    if (!out) {
        cJSON_Delete(out_root);
        fail("cannot write " + out_path.string());
    }
    out << print_json(out_root) << "\n";
    out.close();
    cJSON_Delete(out_root);
}

int main(int argc, char** argv) {
    try {
        if (argc != 3) {
            std::fprintf(stderr, "usage: cpp_parity <contracts_dir> <out_dir>\n");
            return 2;
        }
        const fs::path contracts_dir(argv[1]);
        const fs::path out_dir(argv[2]);
        std::vector<fs::path> files;
        for (const auto& entry : fs::directory_iterator(contracts_dir)) {
            if (entry.is_regular_file() && entry.path().extension() == ".json") {
                files.push_back(entry.path());
            }
        }
        std::sort(files.begin(), files.end());
        if (files.empty()) fail("no contract files found");
        for (const auto& file : files) {
            run_scenario(file, out_dir);
            std::cout << scenario_name(file) << ": ok\n";
        }
        return 0;
    } catch (const std::exception& e) {
        std::cerr << "cpp_parity failed: " << e.what() << "\n";
        return 1;
    }
}
