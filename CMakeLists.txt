cmake_minimum_required(VERSION 3.20)
project(sdv_autosar_like_cpp LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

add_executable(sdv_sim
  src/app/main.cpp
  src/rte/rte.cpp
  src/bsw/timebase.cpp
  src/bsw/logging.cpp
  src/bsw/diag.cpp
  src/swc/engine_swc.cpp
  src/swc/brake_swc.cpp
  src/swc/steering_swc.cpp
  src/swc/vehicledynamics_swc.cpp
  src/swc/driverinput_swc.cpp
  src/swc/safety_swc.cpp
)

target_include_directories(sdv_sim PRIVATE
  src
)

if (MSVC)
  target_compile_options(sdv_sim PRIVATE /W4)
else()
  target_compile_options(sdv_sim PRIVATE -Wall -Wextra -Wpedantic)
endif()
# ---- Testing ----
include(CTest)
enable_testing()

include(FetchContent)

FetchContent_Declare(
  Catch2
  GIT_REPOSITORY https://github.com/catchorg/Catch2.git
  GIT_TAG v3.5.4
)
FetchContent_MakeAvailable(Catch2)

# Test-only: read the shared Model test vectors (tests/vectors/model.json, issue #183)
FetchContent_Declare(
  json
  URL https://github.com/nlohmann/json/releases/download/v3.11.3/json.tar.xz
  URL_HASH SHA256=d6c65aca6b1ed68e7a182f4757257b107ae403032760ed6ef121c9d55e81757d
)
FetchContent_MakeAvailable(json)

add_executable(unit_tests
  tests/test_engine_model.cpp
  tests/test_vehicle_dynamics_model.cpp
  tests/test_engine_swc.cpp
  tests/test_brake_model.cpp
  tests/test_brake_swc.cpp
  tests/test_steering_model.cpp
  tests/test_steering_swc.cpp
  tests/test_safety_swc.cpp
  tests/test_vehicledynamics_swc.cpp
  tests/test_safety_logic.cpp
  tests/test_model_vectors.cpp
  tests/test_watchdog_integration.cpp
  src/swc/engine_swc.cpp
  src/swc/brake_swc.cpp
  src/swc/steering_swc.cpp
  src/swc/safety_swc.cpp
  src/swc/vehicledynamics_swc.cpp
  src/rte/rte.cpp
  src/bsw/timebase.cpp
  src/bsw/logging.cpp
  src/bsw/diag.cpp
)

target_include_directories(unit_tests PRIVATE src)
target_link_libraries(unit_tests PRIVATE Catch2::Catch2WithMain nlohmann_json::nlohmann_json)
target_compile_definitions(unit_tests PRIVATE SDV_VECTORS_DIR="${CMAKE_SOURCE_DIR}/tests/vectors")

add_test(NAME unit_tests COMMAND unit_tests)