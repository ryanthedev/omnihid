cmake_minimum_required(VERSION 3.16)
project(omnihid_test C)

# Strict warnings -- treat warnings as errors for core code
set(CMAKE_C_STANDARD 11)
add_compile_options(-Wall -Wextra -Werror -pedantic)

# Unity test framework (copied from ESP-IDF)
add_library(unity STATIC unity/unity.c)
target_include_directories(unity PUBLIC unity)

# Project source directories
set(MAIN_DIR "${CMAKE_SOURCE_DIR}/../main")

# Core source files (shared across test executables)
set(CORE_SOURCES
    "${MAIN_DIR}/core/target_switcher.c"
    "${MAIN_DIR}/core/hid_bridge.c"
)

# Common include path so #include "core/hid_event.h" works
set(CORE_INCLUDES "${MAIN_DIR}")

# test_target_switcher: Phase 1 tests
add_executable(test_target_switcher
    test_target_switcher.c
    "${MAIN_DIR}/core/target_switcher.c"
)
target_include_directories(test_target_switcher PRIVATE ${CORE_INCLUDES})
target_link_libraries(test_target_switcher PRIVATE unity)

# test_hid_bridge: Phase 2 tests
add_executable(test_hid_bridge
    test_hid_bridge.c
    ${CORE_SOURCES}
)
target_include_directories(test_hid_bridge PRIVATE ${CORE_INCLUDES})
target_link_libraries(test_hid_bridge PRIVATE unity)

# Convenience target: run all tests
add_custom_target(run_tests
    COMMAND test_target_switcher
    COMMAND test_hid_bridge
    DEPENDS test_target_switcher test_hid_bridge
    COMMENT "Running all omnihid tests"
)
