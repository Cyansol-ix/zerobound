; ZeroBound Lightweight Windows Installer (NSIS 3.x Unicode)
; Supports silent install (/S), custom target (/D=...), and optional /VIGEM flag.

Unicode True
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "Sections.nsh"
!include "x64.nsh"

!define PRODUCT_NAME "ZeroBound"
!define PRODUCT_VERSION "0.1.0"
!define PRODUCT_PUBLISHER "ZeroBound"
!define SERVICE_NAME "ZeroBoundService"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_NAME}"

!ifndef BIN_DIR
  !define BIN_DIR "..\..\target\x86_64-pc-windows-msvc\release"
!endif
!ifndef DRIVER_DIR
  !define DRIVER_DIR "..\..\drivers\windows-idd\build\x64\Release"
!endif

Name "${PRODUCT_NAME} ${PRODUCT_VERSION}"
OutFile "ZeroBound-Setup-${PRODUCT_VERSION}-x64.exe"
InstallDir "$PROGRAMFILES64\ZeroBound"
InstallDirRegKey HKLM "${UNINST_KEY}" "InstallLocation"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
SetCompressorDictSize 32

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "ZeroBound Core (Service, Agent, On-Demand UI)" SecCore
  SectionIn RO
  ${IfNot} ${RunningX64}
    Abort "ZeroBound requires 64-bit Windows 10 (2004+) or Windows 11."
  ${EndIf}

  SetRegView 64
  SetOutPath "$INSTDIR"

  ; Stop existing service cleanly during upgrade
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop ${SERVICE_NAME}'
  Sleep 1000

  File "${BIN_DIR}\zb-service.exe"
  File "${BIN_DIR}\zb-agent.exe"
  File "${BIN_DIR}\zb-ui.exe"
  File "${BIN_DIR}\zb_ffi.dll"

  CreateDirectory "$INSTDIR\scripts"
  SetOutPath "$INSTDIR\scripts"
  File "firewall_rules.ps1"

  CreateDirectory "$COMMONAPPDATA\ZeroBound"

  ; Enable SoftwareSASGeneration for SendSAS(FALSE) remote Ctrl+Alt+Del
  WriteRegDWORD HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System" "SoftwareSASGeneration" 1

  ; Configure Windows Defender Firewall rules (UDP 47988, 47990-48010, process P2P rules)
  nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$INSTDIR\scripts\firewall_rules.ps1" -Action Install -InstallDir "$INSTDIR"'
  Pop $0
  ${If} $0 != 0
    DetailPrint "Warning: Firewall configuration returned exit code $0"
  ${EndIf}

  ; Register and start ZeroBoundService (Session 0, LocalSystem, Auto-Start)
  nsExec::ExecToLog '"$SYSDIR\sc.exe" create ${SERVICE_NAME} binPath= "\"$INSTDIR\zb-service.exe\"" start= auto DisplayName= "ZeroBound Remote Desktop Service"'
  nsExec::ExecToLog '"$SYSDIR\sc.exe" description ${SERVICE_NAME} "ZeroBound Session 0 host service for zero-copy capture, UAC injection, privacy screen watchdog, and P2P standby."'
  nsExec::ExecToLog '"$SYSDIR\sc.exe" failure ${SERVICE_NAME} reset= 86400 actions= restart/5000/restart/5000/restart/10000'
  nsExec::ExecToLog '"$SYSDIR\sc.exe" start ${SERVICE_NAME}'

  ; Create Start Menu shortcut for on-demand UI
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\zb-ui.exe"

  ; Write uninstaller and ARP metadata
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKLM "${UNINST_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKLM "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section "ZeroBound Virtual Display Driver (UMDF2 IDD)" SecIdd
  SetOutPath "$INSTDIR\drivers"
  File /nonfatal "${DRIVER_DIR}\ZeroBoundIdd.inf"
  File /nonfatal "${DRIVER_DIR}\ZeroBoundIdd.dll"
  File /nonfatal "${DRIVER_DIR}\ZeroBoundIdd.cat"

  IfFileExists "$INSTDIR\drivers\ZeroBoundIdd.inf" 0 +2
    nsExec::ExecToLog '"$SYSDIR\pnputil.exe" /add-driver "$INSTDIR\drivers\ZeroBoundIdd.inf" /install'
SectionEnd

Section /o "ViGEmBus Virtual Gamepad Driver (Optional)" SecViGEm
  SetOutPath "$INSTDIR\drivers"
  File /nonfatal "${DRIVER_DIR}\ViGEmBus_Setup_x64.msi"

  IfFileExists "$INSTDIR\drivers\ViGEmBus_Setup_x64.msi" 0 +2
    nsExec::ExecToLog '"$SYSDIR\msiexec.exe" /i "$INSTDIR\drivers\ViGEmBus_Setup_x64.msi" /qn /norestart'
SectionEnd

Function .onInit
  ${GetParameters} $R0
  ${GetOptions} $R0 "/VIGEM" $R1
  ${IfNot} ${Errors}
    SectionSetFlags ${SecViGEm} ${SF_SELECTED}
  ${EndIf}
FunctionEnd

Section "Uninstall"
  SetRegView 64

  ; Stop and remove ZeroBoundService
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop ${SERVICE_NAME}'
  Sleep 1000
  nsExec::ExecToLog '"$SYSDIR\sc.exe" delete ${SERVICE_NAME}'

  ; Remove firewall rules idempotently
  IfFileExists "$INSTDIR\scripts\firewall_rules.ps1" 0 +2
    nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$INSTDIR\scripts\firewall_rules.ps1" -Action Uninstall -InstallDir "$INSTDIR"'

  ; Uninstall ZeroBound IDD driver package if installed
  IfFileExists "$INSTDIR\drivers\ZeroBoundIdd.inf" 0 +2
    nsExec::ExecToLog '"$SYSDIR\pnputil.exe" /delete-driver "$INSTDIR\drivers\ZeroBoundIdd.inf" /uninstall /force'

  ; Clean up shortcuts, files, and registry metadata
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"

  Delete "$INSTDIR\zb-service.exe"
  Delete "$INSTDIR\zb-agent.exe"
  Delete "$INSTDIR\zb-ui.exe"
  Delete "$INSTDIR\zb_ffi.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\scripts"
  RMDir /r "$INSTDIR\drivers"
  RMDir "$INSTDIR"

  DeleteRegKey HKLM "${UNINST_KEY}"
SectionEnd
