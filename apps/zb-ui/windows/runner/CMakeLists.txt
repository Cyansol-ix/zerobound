cmake_minimum_required(VERSION 3.20)
project(zb_ui_windows LANGUAGES CXX)

set(BINARY_NAME "zb-ui")

add_executable(${BINARY_NAME} WIN32
  "main.cpp"
  "dcomp_video_host.cpp"
  "flutter_window.cpp"
)

target_compile_features(${BINARY_NAME} PRIVATE cxx_std_20)
target_compile_definitions(${BINARY_NAME} PRIVATE
  UNICODE
  _UNICODE
  NOMINMAX
  WIN32_LEAN_AND_MEAN
)

if(MSVC)
  target_compile_options(${BINARY_NAME} PRIVATE /W4 /WX /EHsc)
  target_link_options(${BINARY_NAME} PRIVATE
    "/DELAYLOAD:d3d11.dll"
    "/DELAYLOAD:dxgi.dll"
    "/DELAYLOAD:dcomp.dll"
  )
else()
  target_compile_options(${BINARY_NAME} PRIVATE -Wall -Wextra -Werror)
endif()

target_include_directories(${BINARY_NAME} PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}"
  "${CMAKE_CURRENT_SOURCE_DIR}/../../../../native/windows/include"
)

if(WIN32)
  target_link_libraries(${BINARY_NAME} PRIVATE
    flutter
    flutter_wrapper_app
    dcomp
    d3d11
    dxgi
    dwmapi
    delayimp
    zb_ffi
  )
endif()
