cmake_minimum_required(VERSION 3.28)
project(zb_native_macos LANGUAGES CXX OBJCXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_OSX_DEPLOYMENT_TARGET "13.0" CACHE STRING "Minimum macOS deployment target")

file(GLOB ZB_MAC_AV_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/av/*.mm")
file(GLOB ZB_MAC_SYS_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/sys/*.mm")

add_library(zb_native_macos STATIC
    ${ZB_MAC_AV_SOURCES}
    ${ZB_MAC_SYS_SOURCES}
)

target_include_directories(zb_native_macos PUBLIC
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

target_compile_options(zb_native_macos PRIVATE
    -Wall -Wextra -Werror -fobjc-arc
)

target_link_libraries(zb_native_macos PRIVATE
    "-framework Foundation"
    "-framework CoreGraphics"
    "-framework CoreMedia"
    "-framework CoreVideo"
    "-framework IOSurface"
    "-framework VideoToolbox"
    "-framework ScreenCaptureKit"
    "-framework Metal"
    "-framework QuartzCore"
    "-framework AppKit"
    "-framework ApplicationServices"
    "-framework Security"
)
