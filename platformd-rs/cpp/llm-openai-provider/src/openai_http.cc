#include "openai_http.h"

#include <curl/curl.h>

#include <kj/async-io.h>
#include <kj/common.h>
#include <kj/debug.h>
#include <kj/exception.h>
#include <nlohmann/json.hpp>

#include <iostream>
#include <memory>
#include <optional>
#include <sstream>
#include <thread>
#include <vector>

namespace darude {

namespace {

size_t writeCallback(char* ptr, size_t size, size_t nmemb, void* userdata) {
  auto* out = static_cast<std::string*>(userdata);
  out->append(ptr, size * nmemb);
  return size * nmemb;
}

struct CurlResult {
  long status;
  std::string body;
  std::string errMsg;  // non-empty only on transport error
};

CurlResult doCurl(const std::string& url,
                  const std::string& apiKey,
                  const std::string& body) {
  CurlResult r{0, {}, {}};
  CURL* curl = curl_easy_init();
  if (!curl) {
    r.errMsg = "curl_easy_init failed";
    return r;
  }
  struct curl_slist* hdrs = nullptr;
  hdrs = curl_slist_append(hdrs, "Content-Type: application/json");
  std::string auth = "Authorization: Bearer " + apiKey;
  hdrs = curl_slist_append(hdrs, auth.c_str());

  curl_easy_setopt(curl, CURLOPT_URL, url.c_str());
  curl_easy_setopt(curl, CURLOPT_HTTPHEADER, hdrs);
  curl_easy_setopt(curl, CURLOPT_POSTFIELDS, body.c_str());
  curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, static_cast<long>(body.size()));
  curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, writeCallback);
  curl_easy_setopt(curl, CURLOPT_WRITEDATA, &r.body);
  curl_easy_setopt(curl, CURLOPT_TIMEOUT, 120L);
  curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);

  CURLcode rc = curl_easy_perform(curl);
  if (rc != CURLE_OK) {
    r.errMsg = curl_easy_strerror(rc);
  } else {
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &r.status);
  }
  curl_slist_free_all(hdrs);
  curl_easy_cleanup(curl);
  return r;
}

}  // namespace

kj::Promise<std::string> openaiPost(
    const std::string& url,
    const std::string& apiKey,
    const std::string& body) {
  auto paf = kj::newPromiseAndCrossThreadFulfiller<std::string>();
  // std::thread requires the captured callable's destructor to be
  // nothrow. kj::Own<...>::~Own() isn't, so capturing the fulfiller
  // directly triggers a "looser exception specification" error in
  // _State_impl. Workaround: heap-allocate the moving captures into
  // a Work struct, capture a raw pointer (trivially destructible),
  // and reclaim ownership inside the lambda body which is noexcept.
  struct Work {
    kj::Own<kj::CrossThreadPromiseFulfiller<std::string>> fulfiller;
    std::string url;
    std::string apiKey;
    std::string body;
  };
  auto* w = new Work{kj::mv(paf.fulfiller), url, apiKey, body};
  std::thread([w]() noexcept {
    std::unique_ptr<Work> own(w);
    auto r = doCurl(own->url, own->apiKey, own->body);
    if (!r.errMsg.empty()) {
      own->fulfiller->reject(
          KJ_EXCEPTION(FAILED, "openai transport: ", r.errMsg));
      return;
    }
    if (r.status < 200 || r.status >= 300) {
      auto preview = r.body.substr(0, 500);
      own->fulfiller->reject(
          KJ_EXCEPTION(FAILED, "openai non-2xx: ",
                       std::to_string(r.status), " ", preview));
      return;
    }
    own->fulfiller->fulfill(kj::mv(r.body));
  }).detach();
  return kj::mv(paf.promise);
}

// ---------------------------------------------------------------
// Streaming variant. Curl-on-worker-thread + cross-thread chunk
// dispatch into the kj event loop via kj::Executor::executeSync.
//
// Each SSE event in OpenAI's stream looks like:
//   data: {"choices":[{"delta":{"content":"hi"},"index":0}]}
//   data: {"choices":[{"delta":{"tool_calls":[...]}}]}
//   ...
//   data: [DONE]
// We accumulate content + tool_calls per choice index and at the
// end synthesise a non-streamed-shape `choices[i].message{content,
// tool_calls}` JSON that the existing agent-loop parse expects.
// On each content delta we also call the user-provided onChunk on
// the kj thread (sink.append usually).

namespace {

using nlohmann::json;

struct StreamState {
  // Per-choice accumulator. Index in the vector = choice index.
  struct Choice {
    std::string role;
    std::string content;
    // Tool-call accumulator. Index into the inner vector = the
    // call's `tool_calls[i].index`. OpenAI streams each tool call
    // in fragments — id + function.name arrive once; arguments
    // arrive piecewise.
    struct ToolCall {
      std::string id;
      std::string type = "function";
      std::string name;
      std::string arguments;
    };
    std::vector<ToolCall> tool_calls;
    std::string finish_reason;
  };
  std::vector<Choice> choices;
  // Usage shows up in the final SSE frame on streaming responses.
  std::optional<int64_t> prompt_tokens;
  std::optional<int64_t> completion_tokens;

  // Buffer for partial SSE event accumulation across writefunc
  // invocations.
  std::string sse_buf;
  // Owned reference to the kj executor for cross-thread dispatch.
  const kj::Executor* executor = nullptr;
  // Owning the closure here so the worker thread can call it across
  // its own lifetime.
  kj::Function<kj::Promise<void>(std::string)>* on_chunk = nullptr;
  // Caught onChunk failure (sink unreachable etc.) — recorded but
  // doesn't abort the curl call; we still want a complete response
  // accumulated for the caller's accounting.
  std::string on_chunk_error;
};

void mergeDelta(StreamState& st, const json& delta_obj, int idx) {
  while (static_cast<int>(st.choices.size()) <= idx) {
    st.choices.push_back({});
  }
  auto& choice = st.choices[idx];
  if (delta_obj.contains("role") && delta_obj["role"].is_string()) {
    choice.role = delta_obj["role"].get<std::string>();
  }
  if (delta_obj.contains("content") && delta_obj["content"].is_string()) {
    auto text = delta_obj["content"].get<std::string>();
    if (!text.empty()) {
      choice.content += text;
      if (st.executor && st.on_chunk) {
        try {
          st.executor->executeSync(
              [chunk = std::move(text), cb = st.on_chunk]() mutable {
                return (*cb)(kj::mv(chunk));
              });
        } catch (kj::Exception& e) {
          if (st.on_chunk_error.empty()) {
            st.on_chunk_error = e.getDescription().cStr();
          }
        }
      }
    }
  }
  if (delta_obj.contains("tool_calls") && delta_obj["tool_calls"].is_array()) {
    for (const auto& tc : delta_obj["tool_calls"]) {
      int tc_idx = tc.value("index", 0);
      while (static_cast<int>(choice.tool_calls.size()) <= tc_idx) {
        choice.tool_calls.push_back({});
      }
      auto& acc = choice.tool_calls[tc_idx];
      if (tc.contains("id") && tc["id"].is_string()) {
        acc.id = tc["id"].get<std::string>();
      }
      if (tc.contains("type") && tc["type"].is_string()) {
        acc.type = tc["type"].get<std::string>();
      }
      if (tc.contains("function") && tc["function"].is_object()) {
        const auto& fn = tc["function"];
        if (fn.contains("name") && fn["name"].is_string()) {
          acc.name = fn["name"].get<std::string>();
        }
        if (fn.contains("arguments") && fn["arguments"].is_string()) {
          acc.arguments += fn["arguments"].get<std::string>();
        }
      }
    }
  }
}

void processSseLine(StreamState& st, const std::string& line) {
  // Skip non-data fields (event:, id:, retry:) and comments.
  if (line.empty() || line[0] == ':') return;
  if (line.compare(0, 5, "data:") != 0) return;
  // data: <payload> — single leading space convention.
  size_t off = 5;
  if (off < line.size() && line[off] == ' ') ++off;
  std::string payload = line.substr(off);
  if (payload == "[DONE]") return;
  json parsed = json::parse(payload, nullptr, false);
  if (parsed.is_discarded()) return;
  if (parsed.contains("usage") && parsed["usage"].is_object()) {
    const auto& u = parsed["usage"];
    if (u.contains("prompt_tokens") && u["prompt_tokens"].is_number()) {
      st.prompt_tokens = u["prompt_tokens"].get<int64_t>();
    }
    if (u.contains("completion_tokens") && u["completion_tokens"].is_number()) {
      st.completion_tokens = u["completion_tokens"].get<int64_t>();
    }
  }
  if (!parsed.contains("choices") || !parsed["choices"].is_array()) return;
  for (const auto& choice : parsed["choices"]) {
    int idx = choice.value("index", 0);
    if (choice.contains("delta") && choice["delta"].is_object()) {
      mergeDelta(st, choice["delta"], idx);
    }
    if (choice.contains("finish_reason") &&
        choice["finish_reason"].is_string()) {
      while (static_cast<int>(st.choices.size()) <= idx) {
        st.choices.push_back({});
      }
      st.choices[idx].finish_reason =
          choice["finish_reason"].get<std::string>();
    }
  }
}

size_t streamWriteCallback(char* ptr, size_t size, size_t nmemb, void* userdata) {
  auto* st = static_cast<StreamState*>(userdata);
  size_t n = size * nmemb;
  st->sse_buf.append(ptr, n);
  // Process complete events; SSE delimits with a blank line ("\n\n"
  // or "\r\n\r\n"). Within an event, lines are separated by "\n".
  while (true) {
    auto pos = st->sse_buf.find("\n\n");
    if (pos == std::string::npos) {
      auto pos_crlf = st->sse_buf.find("\r\n\r\n");
      if (pos_crlf == std::string::npos) break;
      pos = pos_crlf;
    }
    std::string event = st->sse_buf.substr(0, pos);
    // Drop the delimiter (advance by 2 for "\n\n" or 4 for the
    // CRLF case; check which).
    size_t adv = (st->sse_buf.compare(pos, 4, "\r\n\r\n") == 0) ? 4 : 2;
    st->sse_buf.erase(0, pos + adv);
    // Each line in the event:
    std::stringstream ss(event);
    std::string line;
    while (std::getline(ss, line)) {
      if (!line.empty() && line.back() == '\r') line.pop_back();
      processSseLine(*st, line);
    }
  }
  return n;
}

std::string assembleResponseJson(const StreamState& st) {
  json out;
  out["choices"] = json::array();
  for (size_t i = 0; i < st.choices.size(); ++i) {
    const auto& c = st.choices[i];
    json msg = {{"role", c.role.empty() ? "assistant" : c.role}};
    msg["content"] = c.content;
    if (!c.tool_calls.empty()) {
      json tcs = json::array();
      for (const auto& tc : c.tool_calls) {
        tcs.push_back({
            {"id", tc.id},
            {"type", tc.type},
            {"function", {{"name", tc.name}, {"arguments", tc.arguments}}},
        });
      }
      msg["tool_calls"] = tcs;
    }
    json choice = {{"index", static_cast<int>(i)}, {"message", msg}};
    if (!c.finish_reason.empty()) {
      choice["finish_reason"] = c.finish_reason;
    }
    out["choices"].push_back(choice);
  }
  if (st.prompt_tokens || st.completion_tokens) {
    json u = json::object();
    if (st.prompt_tokens) u["prompt_tokens"] = *st.prompt_tokens;
    if (st.completion_tokens) u["completion_tokens"] = *st.completion_tokens;
    out["usage"] = u;
  }
  return out.dump();
}

}  // namespace

kj::Promise<std::string> openaiPostStream(
    const std::string& url,
    const std::string& apiKey,
    const std::string& body,
    kj::Function<kj::Promise<void>(std::string)> onChunk) {
  auto paf = kj::newPromiseAndCrossThreadFulfiller<std::string>();
  // Capture the current thread's kj executor so the worker can post
  // chunks back to the kj loop. getCurrentThreadExecutor() must be
  // called from a kj thread — we're on one (capnp Server method
  // dispatch).
  const auto* exec = &kj::getCurrentThreadExecutor();
  struct Work {
    kj::Own<kj::CrossThreadPromiseFulfiller<std::string>> fulfiller;
    std::string url;
    std::string apiKey;
    std::string body;
    const kj::Executor* exec;
    // Heap-stored so the worker can hand a raw pointer into the
    // curl userdata struct. The closure outlives the curl call
    // because Work owns it.
    kj::Function<kj::Promise<void>(std::string)> onChunk;
  };
  auto* w = new Work{kj::mv(paf.fulfiller), url, apiKey, body, exec,
                     kj::mv(onChunk)};
  std::thread([w]() noexcept {
    std::unique_ptr<Work> own(w);
    StreamState st;
    st.executor = own->exec;
    st.on_chunk = &own->onChunk;
    CURL* curl = curl_easy_init();
    if (!curl) {
      own->fulfiller->reject(
          KJ_EXCEPTION(FAILED, "openai stream: curl_easy_init failed"));
      return;
    }
    struct curl_slist* hdrs = nullptr;
    hdrs = curl_slist_append(hdrs, "Content-Type: application/json");
    hdrs = curl_slist_append(hdrs, "Accept: text/event-stream");
    std::string auth = "Authorization: Bearer " + own->apiKey;
    hdrs = curl_slist_append(hdrs, auth.c_str());
    curl_easy_setopt(curl, CURLOPT_URL, own->url.c_str());
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, hdrs);
    curl_easy_setopt(curl, CURLOPT_POSTFIELDS, own->body.c_str());
    curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE,
                     static_cast<long>(own->body.size()));
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, streamWriteCallback);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &st);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 300L);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    CURLcode rc = curl_easy_perform(curl);
    long status = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    curl_slist_free_all(hdrs);
    curl_easy_cleanup(curl);
    if (rc != CURLE_OK) {
      own->fulfiller->reject(
          KJ_EXCEPTION(FAILED, "openai stream transport: ",
                       curl_easy_strerror(rc)));
      return;
    }
    if (status < 200 || status >= 300) {
      // OpenAI returns an error JSON body on non-2xx, even on the
      // stream endpoint. We've buffered it in sse_buf since
      // streamWriteCallback didn't find any newlines to split on.
      auto preview = st.sse_buf.substr(0, 500);
      own->fulfiller->reject(
          KJ_EXCEPTION(FAILED, "openai stream non-2xx: ",
                       std::to_string(status), " ", preview));
      return;
    }
    if (!st.on_chunk_error.empty()) {
      // Sink unreachable mid-stream: the agent loop still wants
      // the full accumulated response for its step trace. Surface
      // the warning via the fulfiller's reject only if we got
      // nothing useful; otherwise honour the accumulated state.
      // For now: log via stderr and fulfill anyway.
      std::cerr << "openai stream: sink lost mid-stream: "
                << st.on_chunk_error << std::endl;
    }
    own->fulfiller->fulfill(assembleResponseJson(st));
  }).detach();
  return kj::mv(paf.promise);
}

}  // namespace darude
