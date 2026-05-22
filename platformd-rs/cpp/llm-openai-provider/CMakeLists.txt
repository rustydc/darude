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
  ${SCHEMA_DIR}/bootstrap.capnp
  ${SCHEMA_DIR}/llm-chat-v1.capnp
  ${SCHEMA_DIR}/introspectable.capnp
  ${SCHEMA_DIR}/shelf.capnp
  ${SCHEMA_DIR}/wave-v1.capnp
)

add_executable(llm-openai-provider
  src/main.cc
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
