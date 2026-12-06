cmake_minimum_required(VERSION 3.28)
project(zb_windows_idd LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

option(ZB_IDD_BUILD_UMDF_DRIVER "Build full Windows WDK UMDF 2.x + IddCx 1.4+ DLL" OFF)
option(ZB_IDD_BUILD_TESTS "Build cross-platform EDID & IOCTL self-tests" ON)

add_library(zb_idd_core STATIC
    "${CMAKE_CURRENT_SOURCE_DIR}/src/edid_builder.cpp"
    "${CMAKE_CURRENT_SOURCE_DIR}/src/driver.cpp"
)

target_include_directories(zb_idd_core PUBLIC
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
    "${CMAKE_CURRENT_SOURCE_DIR}/src"
)

if(MSVC)
    target_compile_options(zb_idd_core PRIVATE /W4 /WX /O2)
else()
    target_compile_options(zb_idd_core PRIVATE -Wall -Wextra -Werror)
endif()

if(WIN32 AND ZB_IDD_BUILD_UMDF_DRIVER)
    add_library(ZeroBoundIdd SHARED
        "${CMAKE_CURRENT_SOURCE_DIR}/src/edid_builder.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/src/driver.cpp"
    )
    target_compile_definitions(ZeroBoundIdd PRIVATE
        ZB_IDD_BUILD_UMDF_DRIVER=1
        UMDF_VERSION_MAJOR=2
        UMDF_VERSION_MINOR=15
        IDDCX_VERSION_MAJOR=1
        IDDCX_VERSION_MINOR=4
        _WIN32_WINNT=0x0A00
        WIN32_LEAN_AND_MEAN
        NOMINMAX
    )
    target_include_directories(ZeroBoundIdd PRIVATE
        "${CMAKE_CURRENT_SOURCE_DIR}/include"
        "${CMAKE_CURRENT_SOURCE_DIR}/src"
    )
    target_link_libraries(ZeroBoundIdd PRIVATE
        d3d11
        dxgi
        ole32
        WdfDriverStubUm
        IddCxStub
    )
endif()

if(ZB_IDD_BUILD_TESTS)
    enable_testing()
    add_executable(zb_idd_tests
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/test_idd_and_watchdog.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/../../native/windows/src/sys/virtual_display_win.cpp"
    )
    target_include_directories(zb_idd_tests PRIVATE
        "${CMAKE_CURRENT_SOURCE_DIR}/include"
        "${CMAKE_CURRENT_SOURCE_DIR}/src"
        "${CMAKE_CURRENT_SOURCE_DIR}/../../native/windows/include"
        "${CMAKE_CURRENT_SOURCE_DIR}/../../native/windows/src/sys"
    )
    target_link_libraries(zb_idd_tests PRIVATE zb_idd_core)
    if(MSVC)
        target_compile_options(zb_idd_tests PRIVATE /W4 /WX)
    else()
        target_compile_options(zb_idd_tests PRIVATE -Wall -Wextra -Werror)
    endif()
    add_test(NAME zb_idd_and_watchdog_tests COMMAND zb_idd_tests)
endif()
