// Drives the shared contract vectors through the C++ RAII wrapper (public C ABI only)
// and writes raw per-scenario results for cross-language parity validation/normalization.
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
        } else if (op == "hook_respond") {
            if (!value) fail("hook_respond action missing value");
            const uint64_t request_id = need_u64(data, "request_id");
            auto result = runtime.hook_respond(
                request_id, print_json(const_cast<cJSON*>(value)));
            if (!result.is_ok()) fail("hook_respond failed: " + result.error);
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
    const cJSON* hooks = obj(root, "hooks");
    if (cJSON_IsArray(hooks)) {
        const int n = cJSON_GetArraySize(hooks);
        for (int i = 0; i < n; ++i) {
            auto reg = runner.runtime.hook_register(
                print_json(cJSON_GetArrayItem(hooks, i)));
            if (!reg.is_ok()) fail("register hook failed: " + reg.error);
        }
    }
    const cJSON* actions = obj(root, "actions");
    if (cJSON_IsArray(actions)) {
        const int n = cJSON_GetArraySize(actions);
        for (int i = 0; i < n; ++i) {
            auto reg = runner.runtime.action_register(
                print_json(cJSON_GetArrayItem(actions, i)));
            if (!reg.is_ok()) fail("register action failed: " + reg.error);
        }
    }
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

    cJSON* out_root = cJSON_CreateObject();
    cJSON* out_events = cJSON_CreateObject();
    cJSON* out_messages = cJSON_CreateObject();
    cJSON_AddItemToObject(out_root, "events", out_events);
    cJSON_AddItemToObject(out_root, "messages", out_messages);

    for (const auto& alias : runner.alias_order) {
        cJSON* events_list = cJSON_CreateArray();
        cJSON_AddItemToObject(out_events, alias.c_str(), events_list);
        for (const cJSON* event : runner.events[alias]) {
            cJSON_AddItemToArray(events_list, cJSON_Duplicate(event, 1));
        }
        cJSON_AddItemToObject(out_messages, alias.c_str(), cJSON_Duplicate(messages[alias], 1));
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
