cmake_minimum_required(VERSION 3.28)
project(zb_native_win LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

file(GLOB ZB_WIN_AV_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/av/*.cpp")
file(GLOB ZB_WIN_SYS_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/sys/*.cpp")

add_library(zb_native_win STATIC
    ${ZB_WIN_AV_SOURCES}
    ${ZB_WIN_SYS_SOURCES}
)

target_include_directories(zb_native_win PUBLIC
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

if(MSVC)
    target_compile_options(zb_native_win PRIVATE /W4 /O2 /GL /MD)
    target_compile_definitions(zb_native_win PRIVATE _WIN32_WINNT=0x0A00 WIN32_LEAN_AND_MEAN NOMINMAX)
endif()

target_link_libraries(zb_native_win PRIVATE
    d3d11
    dxgi
    dcomp
    ole32
    avrt
    winmm
    setupapi
)
