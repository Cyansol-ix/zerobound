cmake_minimum_required(VERSION 3.22.1)
project(zb_native_android LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

file(GLOB ZB_AND_AV_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/av/*.cpp")
file(GLOB ZB_AND_SYS_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/sys/*.cpp")

add_library(zb_native_android STATIC
    ${ZB_AND_AV_SOURCES}
    ${ZB_AND_SYS_SOURCES}
)

target_include_directories(zb_native_android PUBLIC
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

target_compile_options(zb_native_android PRIVATE
    -Wall -Wextra -Werror
)

target_link_libraries(zb_native_android PRIVATE
    android
    mediandk
    aaudio
    log
)
