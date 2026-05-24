cmake_minimum_required(VERSION 3.16)
project(darude-llm-openai-provider-cpp CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
add_compile_options(-Wall -Wextra -Wno-unused-parameter)

find_package(CapnProto REQUIRED)
find_package(CURL REQUIRED)
find_package(nlohmann_json 3 REQUIRED)

# capnp's CMake helper compiles .capnp files. We point it at the
# shared schemas dir; CAPNPC_SRC_PREFIX = schemas root so generated
# names match (#include "introspectable.capnp.h", not "../../...").
set(SCHEMA_DIR ${CMAKE_CURRENT_SOURCE_DIR}/../../schemas)
set(CAPNPC_SRC_PREFIX ${SCHEMA_DIR})
set(CAPNPC_OUTPUT_DIR ${CMAKE_CURRENT_BINARY_DIR}/capnp-gen)
file(MAKE_DIRECTORY ${CAPNPC_OUTPUT_DIR})

capnp_generate_cpp(CAPNP_SRCS CAPNP_HDRS
  ${SCHEMA_DIR}/accept-cap.capnp
  ${SCHEMA_DIR}/bootstrap.capnp
  ${SCHEMA_DIR}/llm-chat-v1.capnp
  ${SCHEMA_DIR}/introspectable.capnp
  ${SCHEMA_DIR}/shelf.capnp
  ${SCHEMA_DIR}/wave-v1.capnp
)

# Test-only schema. Also produce the .schema.bin (CGR) so the
# integration test can feed it through SchemaLoader at runtime,
# mirroring what an OpaqueCap carries on the wire.
set(TEST_SCHEMA_DIR ${CMAKE_CURRENT_SOURCE_DIR}/tests)
set(CAPNPC_SRC_PREFIX ${TEST_SCHEMA_DIR})
capnp_generate_cpp(TEST_CAPNP_SRCS TEST_CAPNP_HDRS
  ${TEST_SCHEMA_DIR}/hello.capnp
)
set(HELLO_SCHEMA_BIN ${CMAKE_CURRENT_BINARY_DIR}/hello.schema.bin)
add_custom_command(
  OUTPUT ${HELLO_SCHEMA_BIN}
  COMMAND capnp compile -o- --src-prefix=${TEST_SCHEMA_DIR}
          ${TEST_SCHEMA_DIR}/hello.capnp > ${HELLO_SCHEMA_BIN}
  DEPENDS ${TEST_SCHEMA_DIR}/hello.capnp
  COMMENT "Generating hello.schema.bin (CGR for test)"
  VERBATIM
)
add_custom_target(hello_schema_bin ALL DEPENDS ${HELLO_SCHEMA_BIN})

add_executable(llm-openai-provider
  src/main.cc
  src/llm_chat_v1_impl.cc
  src/openai_http.cc
  src/tool_schema.cc
  src/agent.cc
  ${CAPNP_SRCS}
)
target_include_directories(llm-openai-provider PRIVATE
  ${CMAKE_CURRENT_BINARY_DIR}
  ${CAPNPC_OUTPUT_DIR}
  src
)
target_link_libraries(llm-openai-provider PRIVATE
  CapnProto::capnp
  CapnProto::capnp-rpc
  CapnProto::kj
  CapnProto::kj-async
  CURL::libcurl
  nlohmann_json::nlohmann_json
)

# ---- Test target ----
add_executable(test_agent
  tests/test_agent.cc
  src/llm_chat_v1_impl.cc
  src/openai_http.cc
  src/tool_schema.cc
  src/agent.cc
  ${CAPNP_SRCS}
  ${TEST_CAPNP_SRCS}
)
add_dependencies(test_agent hello_schema_bin)
target_include_directories(test_agent PRIVATE
  ${CMAKE_CURRENT_BINARY_DIR}
  ${CAPNPC_OUTPUT_DIR}
  src
)
target_link_libraries(test_agent PRIVATE
  CapnProto::capnp
  CapnProto::capnp-rpc
  CapnProto::kj
  CapnProto::kj-async
  CURL::libcurl
  nlohmann_json::nlohmann_json
)

add_executable(test_cap_ref
  tests/test_cap_ref.cc
  src/llm_chat_v1_impl.cc
  src/openai_http.cc
  src/tool_schema.cc
  src/agent.cc
  ${CAPNP_SRCS}
  ${TEST_CAPNP_SRCS}
)
add_dependencies(test_cap_ref hello_schema_bin)
target_include_directories(test_cap_ref PRIVATE
  ${CMAKE_CURRENT_BINARY_DIR}
  ${CAPNPC_OUTPUT_DIR}
  src
)
target_link_libraries(test_cap_ref PRIVATE
  CapnProto::capnp
  CapnProto::capnp-rpc
  CapnProto::kj
  CapnProto::kj-async
  CURL::libcurl
  nlohmann_json::nlohmann_json
)

add_executable(test_agent_stream
  tests/test_agent_stream.cc
  src/llm_chat_v1_impl.cc
  src/openai_http.cc
  src/tool_schema.cc
  src/agent.cc
  ${CAPNP_SRCS}
  ${TEST_CAPNP_SRCS}
)
add_dependencies(test_agent_stream hello_schema_bin)
target_include_directories(test_agent_stream PRIVATE
  ${CMAKE_CURRENT_BINARY_DIR}
  ${CAPNPC_OUTPUT_DIR}
  src
)
target_link_libraries(test_agent_stream PRIVATE
  CapnProto::capnp
  CapnProto::capnp-rpc
  CapnProto::kj
  CapnProto::kj-async
  CURL::libcurl
  nlohmann_json::nlohmann_json
)

enable_testing()
add_test(
  NAME test_agent
  COMMAND test_agent ${HELLO_SCHEMA_BIN}
)
add_test(
  NAME test_cap_ref
  COMMAND test_cap_ref ${HELLO_SCHEMA_BIN}
)
add_test(
  NAME test_agent_stream
  COMMAND test_agent_stream ${HELLO_SCHEMA_BIN}
)
