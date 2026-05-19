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

# Test executable
add_executable(omnihid_test
    test_target_switcher.c
    "${MAIN_DIR}/core/target_switcher.c"
)

target_include_directories(omnihid_test PRIVATE
    "${MAIN_DIR}"    # So #include "core/hid_event.h" works
)

target_link_libraries(omnihid_test PRIVATE unity)
