#include "flutter_window.h"

#ifdef _WIN32
#include <flutter/dart_project.h>
#include <windows.h>

int APIENTRY wWinMain(
    _In_ HINSTANCE instance,
    _In_opt_ HINSTANCE prev,
    _In_ wchar_t* command_line,
    _In_ int show_command) {
  (void)instance;
  (void)prev;
  (void)command_line;
  (void)show_command;

  // Enforce Per-Monitor DPI Awareness v2 per doc 03 §2.3 for exact physical pixel mapping.
  SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

  const HRESULT com_hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
  if (FAILED(com_hr)) {
    return EXIT_FAILURE;
  }

  flutter::DartProject project(L"data");
  zerobound::win::FlutterWindow window(project);
  if (!window.Create(L"ZeroBound", CW_USEDEFAULT, CW_USEDEFAULT, 1280, 760)) {
    CoUninitialize();
    return EXIT_FAILURE;
  }

  MSG msg{};
  while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
    TranslateMessage(&msg);
    DispatchMessageW(&msg);
  }

  CoUninitialize();
  return EXIT_SUCCESS;
}
#else
#include <cstdlib>

int main() {
  // Portable syntax-check entry point on non-Windows hosts; verifies 24-byte UiDetach wire encoding.
  const auto frame = zerobound::win::EncodeBinaryUiDetachFrame(1u, 1000u, 1000u);
  return (frame[0] == 0x42u && frame[1] == 0x5Au && frame[2] == 0x01u) ? EXIT_SUCCESS : EXIT_FAILURE;
}
#endif
