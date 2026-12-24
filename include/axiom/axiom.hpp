// AxIom C++17 RAII wrapper over the stable C ABI (v1).
// Header-only; no JSON library required. All strings cross the ABI as UTF-8 JSON.
#ifndef AXIOM_HPP
#define AXIOM_HPP

#include "axiom/axiom.h"

#include <cstdint>
#include <cstddef>
#include <string>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

namespace axiom {

namespace detail {

inline std::string last_error() {
    const char* raw = axiom_last_error(nullptr);
    return raw ? std::string(raw) : std::string("{}");
}

inline int32_t code_from_error_json(const std::string& json, int32_t fallback) {
    const std::string key = "\"code\":\"";
    const auto pos = json.find(key);
    if (pos == std::string::npos) {
        return fallback;
    }
    const auto start = pos + key.size();
    const auto end = json.find('"', start);
    if (end == std::string::npos) {
        return fallback;
    }
    const std::string code = json.substr(start, end - start);
    if (code == "invalid_argument") return AXIOM_ERROR_INVALID_ARGUMENT;
    if (code == "invalid_state") return AXIOM_ERROR_INVALID_STATE;
    if (code == "not_found") return AXIOM_ERROR_NOT_FOUND;
    if (code == "session_busy") return AXIOM_ERROR_SESSION_BUSY;
    if (code == "provider_error") return AXIOM_ERROR_PROVIDER_ERROR;
    if (code == "cancelled") return AXIOM_ERROR_CANCELLED;
    if (code == "internal") return AXIOM_ERROR_INTERNAL;
    if (code == "abi_mismatch") return AXIOM_ERROR_ABI_MISMATCH;
    if (code == "permission_denied") return AXIOM_ERROR_PERMISSION_DENIED;
    return fallback;
}

struct RuntimeHandle {
    axiom_runtime_t* ptr = nullptr;

    explicit RuntimeHandle(axiom_runtime_t* p) : ptr(p) {}
    RuntimeHandle(const RuntimeHandle&) = delete;
    RuntimeHandle& operator=(const RuntimeHandle&) = delete;
    ~RuntimeHandle() {
        if (ptr) {
            axiom_runtime_free(ptr);
            ptr = nullptr;
        }
    }
};

struct StringDeleter {
    void (*deleter)(char*) = nullptr;
    void operator()(char* p) const noexcept {
        if (p && deleter) {
            deleter(p);
        }
    }
};

using UniqueString = std::unique_ptr<char, StringDeleter>;

inline UniqueString wrap_string(char* ptr, void (*deleter)(char*)) {
    return UniqueString(ptr, StringDeleter{deleter});
}


}  // namespace detail

template <typename T>
struct Result {
    int32_t code = AXIOM_ERROR_INTERNAL;
    std::string error;
    std::optional<T> value;

    static Result ok(T v) {
        Result r;
        r.code = AXIOM_OK;
        r.value.emplace(std::move(v));
        return r;
    }

    static Result fail(int32_t c, std::string e) {
        Result r;
        r.code = c;
        r.error = std::move(e);
        return r;
    }

    bool is_ok() const { return code == AXIOM_OK && value.has_value(); }
    explicit operator bool() const { return is_ok(); }
    T& operator*() { return *value; }
    const T& operator*() const { return *value; }
    T* operator->() { return &*value; }
    const T* operator->() const { return &*value; }
};

template <>
struct Result<void> {
    int32_t code = AXIOM_ERROR_INTERNAL;
    std::string error;

    static Result ok() {
        Result r;
        r.code = AXIOM_OK;
        return r;
    }

    static Result fail(int32_t c, std::string e) {
        Result r;
        r.code = c;
        r.error = std::move(e);
        return r;
    }

    bool is_ok() const { return code == AXIOM_OK; }
    explicit operator bool() const { return is_ok(); }
};

namespace detail {

inline Result<void> status_result(int32_t code) {
    if (code == AXIOM_OK) {
        return Result<void>::ok();
    }
    return Result<void>::fail(code, last_error());
}

inline Result<std::string> json_string_result(int32_t code, char* out, void (*deleter)(char*)) {
    if (code != AXIOM_OK) {
        return Result<std::string>::fail(code, last_error());
    }
    UniqueString guard = wrap_string(out, deleter);
    if (!guard) {
        return Result<std::string>::fail(AXIOM_ERROR_INTERNAL, "null JSON output");
    }
    return Result<std::string>::ok(std::string(guard.get()));
}


}  // namespace detail

class EventStream {
public:
    EventStream() = default;
    EventStream(std::shared_ptr<detail::RuntimeHandle> runtime, axiom_stream_t* stream)
        : runtime_(std::move(runtime)), stream_(stream) {}

    EventStream(EventStream&& other) noexcept
        : runtime_(std::move(other.runtime_)), stream_(other.stream_) {
        other.stream_ = nullptr;
    }
    EventStream& operator=(EventStream&& other) noexcept {
        if (this != &other) {
            close();
            runtime_ = std::move(other.runtime_);
            stream_ = other.stream_;
            other.stream_ = nullptr;
        }
        return *this;
    }
    EventStream(const EventStream&) = delete;
    EventStream& operator=(const EventStream&) = delete;

    ~EventStream() { close(); }

    /// Polls the next event batch. Timeout returns code 1 with no value and no error.
    Result<std::string> poll(uint32_t timeout_ms = 0) {
        if (!stream_) {
            return Result<std::string>::fail(AXIOM_ERROR_INVALID_STATE, "stream is closed");
        }
        char* out = nullptr;
        const int32_t code = axiom_stream_poll(stream_, timeout_ms, &out);
        if (code == AXIOM_POLL_TIMEOUT) {
            Result<std::string> r;
            r.code = AXIOM_POLL_TIMEOUT;
            return r;
        }
        return detail::json_string_result(code, out, &axiom_events_free);
    }

    /// Closes the cursor first, then releases the runtime ownership reference.
    void close() {
        if (stream_) {
            axiom_stream_close(stream_);
            stream_ = nullptr;
        }
        runtime_.reset();
    }

    bool closed() const { return stream_ == nullptr; }

private:
    std::shared_ptr<detail::RuntimeHandle> runtime_;
    axiom_stream_t* stream_ = nullptr;
};

class Runtime;

class Session {
public:
    Session() = default;
    Session(std::shared_ptr<detail::RuntimeHandle> runtime, uint64_t id)
        : runtime_(std::move(runtime)), id_(id) {}

    uint64_t id() const { return id_; }

    Result<uint64_t> submit(const std::string& input_json) const;
    Result<void> cancel(uint64_t turn_id) const;
    Result<void> cancel_invocation(uint64_t invocation_id) const;
    Result<void> set_context(const std::string& context) const;
    Result<void> clear_context() const;
    Result<EventStream> subscribe(uint64_t after_seq = 0) const;
    Result<std::string> export_messages() const;

private:
    std::shared_ptr<detail::RuntimeHandle> runtime_;
    uint64_t id_ = 0;
};

class Runtime {
public:
    Runtime() = default;

    Runtime(Runtime&&) noexcept = default;
    Runtime& operator=(Runtime&&) noexcept = default;
    Runtime(const Runtime&) = delete;
    Runtime& operator=(const Runtime&) = delete;

    /// Checks ABI = 1, then creates a runtime from a RuntimeConfig JSON string.
    static Result<Runtime> create(const std::string& config_json) {
        if (axiom_abi_version() != 1) {
            return Result<Runtime>::fail(
                AXIOM_ERROR_ABI_MISMATCH,
                "{\"code\":\"abi_mismatch\",\"message\":\"C ABI version mismatch\"}");
        }
        axiom_runtime_t* ptr = axiom_runtime_create(config_json.c_str());
        if (!ptr) {
            const std::string err = detail::last_error();
            return Result<Runtime>::fail(detail::code_from_error_json(err, AXIOM_ERROR_INTERNAL), err);
        }
        Runtime rt;
        rt.handle_ = std::make_shared<detail::RuntimeHandle>(ptr);
        return Result<Runtime>::ok(std::move(rt));
    }

    Result<void> shutdown() const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_runtime_shutdown(handle_->ptr));
    }

    Result<uint64_t> session_create(const std::string& session_config_json) const {
        if (!handle_) return Result<uint64_t>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        uint64_t id = 0;
        const int32_t code = axiom_session_create(handle_->ptr, session_config_json.c_str(), &id);
        if (code != AXIOM_OK) {
            return Result<uint64_t>::fail(code, detail::last_error());
        }
        return Result<uint64_t>::ok(id);
    }

    Result<uint64_t> create_session(const std::string& session_config_json) const {
        return session_create(session_config_json);
    }

    /// Restores a session with a preserved ID and inline committed history (default memory store).
    /// `restore_json` is `{"session_id":u64,"profile":AgentProfile,"messages":[Message]}`.
    Result<uint64_t> session_restore(const std::string& restore_json) const {
        if (!handle_) return Result<uint64_t>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        uint64_t id = 0;
        const int32_t code = axiom_session_restore(handle_->ptr, restore_json.c_str(), &id);
        if (code != AXIOM_OK) {
            return Result<uint64_t>::fail(code, detail::last_error());
        }
        return Result<uint64_t>::ok(id);
    }

    Result<uint64_t> restore_session(const std::string& restore_json) const {
        return session_restore(restore_json);
    }

    Result<void> session_delete(uint64_t session_id) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_session_delete(handle_->ptr, session_id));
    }

    Result<void> delete_session(uint64_t session_id) const {
        return session_delete(session_id);
    }

    Result<std::vector<uint64_t>> session_list() const {
        if (!handle_) {
            return Result<std::vector<uint64_t>>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        }
        char* out = nullptr;
        const int32_t code = axiom_session_list(handle_->ptr, &out);
        if (code != AXIOM_OK) {
            return Result<std::vector<uint64_t>>::fail(code, detail::last_error());
        }
        detail::UniqueString guard = detail::wrap_string(out, &axiom_string_free);
        std::vector<uint64_t> ids;
        if (!guard) {
            return Result<std::vector<uint64_t>>::fail(AXIOM_ERROR_INTERNAL, "null session list");
        }
        const std::string text(guard.get());
        size_t i = 0;
        auto skip_ws = [&]() {
            while (i < text.size() && (text[i] == ' ' || text[i] == '\n' || text[i] == '\t')) ++i;
        };
        skip_ws();
        if (i >= text.size() || text[i] != '[') {
            return Result<std::vector<uint64_t>>::fail(AXIOM_ERROR_INTERNAL, "invalid session list JSON");
        }
        ++i;
        skip_ws();
        if (i < text.size() && text[i] == ']') {
            return Result<std::vector<uint64_t>>::ok(ids);
        }
        while (i < text.size()) {
            skip_ws();
            uint64_t value = 0;
            bool any = false;
            while (i < text.size() && text[i] >= '0' && text[i] <= '9') {
                any = true;
                value = value * 10 + static_cast<uint64_t>(text[i] - '0');
                ++i;
            }
            if (!any) {
                return Result<std::vector<uint64_t>>::fail(AXIOM_ERROR_INTERNAL, "invalid session list JSON");
            }
            ids.push_back(value);
            skip_ws();
            if (i < text.size() && text[i] == ',') {
                ++i;
                continue;
            }
            if (i < text.size() && text[i] == ']') {
                break;
            }
            return Result<std::vector<uint64_t>>::fail(AXIOM_ERROR_INTERNAL, "invalid session list JSON");
        }
        return Result<std::vector<uint64_t>>::ok(ids);
    }

    Result<std::vector<uint64_t>> list_sessions() const { return session_list(); }

    /// Lists `{session_id, profile}` objects as a JSON array string.
    Result<std::string> session_list_info() const {
        if (!handle_) return Result<std::string>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        char* out = nullptr;
        const int32_t code = axiom_session_list_info(handle_->ptr, &out);
        return detail::json_string_result(code, out, &axiom_string_free);
    }

    Result<std::string> list_session_infos() const { return session_list_info(); }

    Result<Session> session(uint64_t session_id) const {
        if (!handle_) return Result<Session>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return Result<Session>::ok(Session(handle_, session_id));
    }

    Result<uint64_t> session_submit(uint64_t session_id, const std::string& input_json) const {
        if (!handle_) return Result<uint64_t>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        uint64_t turn = 0;
        const int32_t code =
            axiom_session_submit(handle_->ptr, session_id, input_json.c_str(), &turn);
        if (code != AXIOM_OK) {
            return Result<uint64_t>::fail(code, detail::last_error());
        }
        return Result<uint64_t>::ok(turn);
    }

    Result<void> session_cancel(uint64_t session_id, uint64_t turn_id) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_session_cancel(handle_->ptr, session_id, turn_id));
    }

    Result<void> session_cancel_invocation(uint64_t session_id, uint64_t invocation_id) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(
            axiom_session_cancel_invocation(handle_->ptr, session_id, invocation_id));
    }

    Result<EventStream> session_subscribe(uint64_t session_id, uint64_t after_seq = 0) const {
        if (!handle_) return Result<EventStream>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        axiom_stream_t* stream = axiom_session_subscribe(handle_->ptr, session_id, after_seq);
        if (!stream) {
            const std::string err = detail::last_error();
            return Result<EventStream>::fail(detail::code_from_error_json(err, AXIOM_ERROR_INTERNAL), err);
        }
        return Result<EventStream>::ok(EventStream(handle_, stream));
    }

    Result<std::string> session_export_messages(uint64_t session_id) const {
        if (!handle_) return Result<std::string>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        char* out = nullptr;
        const int32_t code = axiom_session_export_messages(handle_->ptr, session_id, &out);
        return detail::json_string_result(code, out, &axiom_string_free);
    }

    Result<void> tool_register(const std::string& tool_spec_json) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_tool_register(handle_->ptr, tool_spec_json.c_str()));
    }

    Result<void> register_tool(const std::string& tool_spec_json) const {
        return tool_register(tool_spec_json);
    }

    Result<void> tool_unregister(const std::string& name) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_tool_unregister(handle_->ptr, name.c_str()));
    }

    Result<void> unregister_tool(const std::string& name) const { return tool_unregister(name); }

    Result<void> tool_complete(uint64_t invocation_id, const std::string& output_json) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(
            axiom_tool_complete(handle_->ptr, invocation_id, output_json.c_str()));
    }

    Result<void> complete_tool(uint64_t invocation_id, const std::string& output_json) const {
        return tool_complete(invocation_id, output_json);
    }

    Result<void> tool_progress(uint64_t invocation_id, const std::string& delta) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(
            axiom_tool_progress(handle_->ptr, invocation_id, delta.c_str()));
    }

    Result<uint64_t> hook_register(const std::string& hook_config_json) const {
        if (!handle_) return Result<uint64_t>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        uint64_t id = 0;
        const int32_t code =
            axiom_hook_register(handle_->ptr, hook_config_json.c_str(), &id);
        if (code != AXIOM_OK) {
            return Result<uint64_t>::fail(code, detail::last_error());
        }
        return Result<uint64_t>::ok(id);
    }

    Result<void> hook_unregister(uint64_t hook_id) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_hook_unregister(handle_->ptr, hook_id));
    }

    Result<void> hook_respond(uint64_t request_id, const std::string& response_json) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(
            axiom_hook_respond(handle_->ptr, request_id, response_json.c_str()));
    }

    Result<void> action_register(const std::string& action_json) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_action_register(handle_->ptr, action_json.c_str()));
    }

    Result<void> action_unregister(const std::string& name) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_action_unregister(handle_->ptr, name.c_str()));
    }

    Result<void> provider_register_bridge(const std::string& bridge_config_json) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(
            axiom_provider_register_bridge(handle_->ptr, bridge_config_json.c_str()));
    }

    Result<void> register_provider_bridge(const std::string& bridge_config_json) const {
        return provider_register_bridge(bridge_config_json);
    }

    Result<void> provider_emit(uint64_t request_id, const std::string& chunk_json) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(
            axiom_provider_emit(handle_->ptr, request_id, chunk_json.c_str()));
    }

    Result<void> provider_complete(uint64_t request_id,
                                   const std::optional<std::string>& error_json = std::nullopt) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_provider_complete(
            handle_->ptr, request_id, error_json ? error_json->c_str() : nullptr));
    }

    Result<void> set_log_callback(axiom_log_callback_t callback) const {
        if (!handle_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "runtime is empty");
        return detail::status_result(axiom_set_log_callback(handle_->ptr, callback));
    }

    std::shared_ptr<detail::RuntimeHandle> handle() const { return handle_; }

private:
    std::shared_ptr<detail::RuntimeHandle> handle_;
};

inline Result<uint64_t> Session::submit(const std::string& input_json) const {
    if (!runtime_) return Result<uint64_t>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    uint64_t turn = 0;
    const int32_t code =
        axiom_session_submit(runtime_->ptr, id_, input_json.c_str(), &turn);
    if (code != AXIOM_OK) {
        return Result<uint64_t>::fail(code, detail::last_error());
    }
    return Result<uint64_t>::ok(turn);
}

inline Result<void> Session::cancel(uint64_t turn_id) const {
    if (!runtime_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    return detail::status_result(axiom_session_cancel(runtime_->ptr, id_, turn_id));
}

inline Result<void> Session::cancel_invocation(uint64_t invocation_id) const {
    if (!runtime_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    return detail::status_result(
        axiom_session_cancel_invocation(runtime_->ptr, id_, invocation_id));
}

inline Result<void> Session::set_context(const std::string& context) const {
    if (!runtime_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    return detail::status_result(axiom_session_set_context(runtime_->ptr, id_, context.c_str()));
}

inline Result<void> Session::clear_context() const {
    if (!runtime_) return Result<void>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    return detail::status_result(axiom_session_set_context(runtime_->ptr, id_, nullptr));
}

inline Result<EventStream> Session::subscribe(uint64_t after_seq) const {
    if (!runtime_) {
        return Result<EventStream>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    }
    axiom_stream_t* stream = axiom_session_subscribe(runtime_->ptr, id_, after_seq);
    if (!stream) {
        const std::string err = detail::last_error();
        return Result<EventStream>::fail(detail::code_from_error_json(err, AXIOM_ERROR_INTERNAL), err);
    }
    return Result<EventStream>::ok(EventStream(runtime_, stream));
}

inline Result<std::string> Session::export_messages() const {
    if (!runtime_) return Result<std::string>::fail(AXIOM_ERROR_INVALID_STATE, "session is empty");
    char* out = nullptr;
    const int32_t code = axiom_session_export_messages(runtime_->ptr, id_, &out);
    return detail::json_string_result(code, out, &axiom_string_free);
}

}  // namespace axiom

#endif  // AXIOM_HPP
