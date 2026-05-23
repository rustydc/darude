// libcurl-backed HTTPS POST → kj::Promise<std::string>.
//
// Why a thread: kj's event loop is single-threaded and libcurl's
// easy interface is blocking. Rather than wire the multi interface
// into kj's poller, we shell out each call to a one-shot std::thread
// and bridge back via a cross-thread fulfiller. Latency dominates
// (round-trips to OpenAI), so the thread overhead is in the noise.

#pragma once

#include <kj/async.h>
#include <kj/string.h>
#include <string>

namespace darude {

// POST JSON body to `url` with `Authorization: Bearer <apiKey>`.
// Returns response body on 2xx, rejects the promise with the
// status code + first 500 chars of the body otherwise.
kj::Promise<std::string> openaiPost(
    const std::string& url,
    const std::string& apiKey,
    const std::string& jsonBody);

}  // namespace darude
