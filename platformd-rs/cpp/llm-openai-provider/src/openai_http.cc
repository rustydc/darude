#include "openai_http.h"

#include <curl/curl.h>

#include <kj/exception.h>
#include <kj/common.h>
#include <kj/debug.h>
#include <memory>
#include <thread>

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

}  // namespace darude
