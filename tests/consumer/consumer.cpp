// Independent external consumer: uses only installed AxIom headers/config and the shared or
// static C++ wrapper. No source-tree references.
#include "axiom/axiom.hpp"

#include <cstdio>
#include <cstdlib>
#include <string>

#define CHECK(cond)                                                              \
    do {                                                                         \
        if (!(cond)) {                                                           \
            std::fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            std::exit(1);                                                        \
        }                                                                        \
    } while (0)

int main() {
    CHECK(axiom_abi_version() == 1);
    CHECK(std::string(axiom_version()) == "0.0.1");
    auto rt = axiom::Runtime::create("{}");
    CHECK(rt.is_ok());
    CHECK(rt->provider_register_bridge("{\"id\":\"script\"}").is_ok());
    auto sid = rt->session_create(
        "{\"profile\":{\"provider_id\":\"script\",\"model\":\"fixture\",\"tools\":[]}}");
    CHECK(sid.is_ok());
    auto session = rt->session(*sid);
    CHECK(session.is_ok());
    auto stream_res = session->subscribe(0);
    CHECK(stream_res.is_ok());
    axiom::EventStream stream = std::move(*stream_res);
    auto first = stream.poll(1000);
    CHECK(first.is_ok());
    CHECK(first->find("session.created") != std::string::npos);
    auto turn = session->submit("{\"text\":\"consumer\"}");
    CHECK(turn.is_ok());
    bool completed = false;
    for (int i = 0; i < 200 && !completed; ++i) {
        auto batch = stream.poll(100);
        if (batch.code == AXIOM_POLL_TIMEOUT) continue;
        CHECK(batch.is_ok());
        if (batch->find("provider.request") != std::string::npos) {
            // Extract request_id without a JSON library: find the first one after "\"request_id\":".
            const auto pos = batch->find("\"request_id\":");
            CHECK(pos != std::string::npos);
            const uint64_t rid = std::stoull(batch->substr(pos + 13));
            CHECK(rt->provider_emit(rid, "{\"type\":\"text_delta\",\"delta\":\"ok\"}").is_ok());
            CHECK(rt->provider_emit(rid, "{\"type\":\"usage\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}").is_ok());
            CHECK(rt->provider_emit(rid, "{\"type\":\"finish\",\"reason\":\"stop\"}").is_ok());
            CHECK(rt->provider_complete(rid).is_ok());
        }
        if (batch->find("turn.completed") != std::string::npos) completed = true;
    }
    CHECK(completed);
    auto exported = session->export_messages();
    CHECK(exported.is_ok());
    CHECK(exported->find("ok") != std::string::npos);
    // Timeout has code 1, no value, and no error string.
    auto timeout = stream.poll(0);
    CHECK(timeout.code == AXIOM_POLL_TIMEOUT);
    CHECK(!timeout.value.has_value());
    CHECK(timeout.error.empty());
    // Moving the stream keeps ownership single; closing is idempotent.
    axiom::EventStream moved = std::move(stream);
    CHECK(stream.closed());
    moved.close();
    moved.close();
    CHECK(rt->shutdown().is_ok());
    // Runtime wrapper and session handles release cleanly when they go out of scope.
    std::printf("AxIom external consumer ok\n");
    return 0;
}
