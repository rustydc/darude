@0xc8a7f43e1b2d4a02;
# llm.chat.v1 — direct port of packages/runtime/src/interfaces/llm-chat-v1.ts.
#
# Wire signature only. Constraint schema (model allowlist, budget,
# rate limits) is private to whichever component enforces them.

interface LlmChatV1 {
  chat @0 (req :Request) -> (resp :Response);

  struct Message {
    role    @0 :Role;
    content @1 :Text;
  }

  enum Role {
    system    @0;
    user      @1;
    assistant @2;
  }

  struct Request {
    messages        @0 :List(Message);
    model           @1 :Text;     # empty = caller has no preference
    temperature     @2 :Float32;  # NaN = unset
    maxOutputTokens @3 :UInt32;   # 0 = unset
  }

  struct Response {
    text               @0 :Text;
    model              @1 :Text;
    inputTokens        @2 :UInt32;  # 0 if provider didn't report
    outputTokens       @3 :UInt32;
    providerResponseId @4 :Text;
  }
}
