; pido Windows installer (NSIS).
; Packages the same tree as the release zip: pido.exe + LICENSE + the
; bundled pi (pi-bundle/ holds package.json, dist/bundle/cli.js and
; node/bin/node.exe — see pi-rpc's pi_bundle_dir). Build from the repo
; root with the stage dir in place:
;   "C:\Program Files (x86)\NSIS\makensis.exe" pido.nsi
; Version bumps by hand, matching crates/pido/Cargo.toml.

Unicode true

!define APP_NAME "pido"
!define APP_VERSION "0.6.1"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "pido-${APP_VERSION}-windows-x64-setup.exe"
InstallDir "$PROGRAMFILES64\${APP_NAME}"
InstallDirRegKey HKLM "Software\${APP_NAME}" "InstallDir"
RequestExecutionLevel admin
SetCompressor /SOLID lzma

VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
VIAddVersionKey "FileVersion" "${APP_VERSION}.0"
VIAddVersionKey "FileDescription" "${APP_NAME} installer"
VIAddVersionKey "LegalCopyright" "MIT License"

!include "MUI2.nsh"
!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_LICENSE "LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\pido.exe"
!define MUI_FINISHPAGE_RUN_TEXT "运行 pido"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetOutPath "$INSTDIR"
  File "stage\pido-0.6.1-windows-x64\pido.exe"
  File "stage\pido-0.6.1-windows-x64\LICENSE"

  ; The bundled pi goes in beside the exe, where pi_bundle_dir() looks.
  SetOutPath "$INSTDIR\pi-bundle"
  File /r "stage\pido-0.6.1-windows-x64\pi-bundle\*.*"

  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKLM "Software\${APP_NAME}" "InstallDir" $INSTDIR

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\pido.lnk" "$INSTDIR\pido.exe"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\卸载 pido.lnk" "$INSTDIR\uninstall.exe"

  WriteRegStr HKLM "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKLM "${UNINST_KEY}" "Publisher" "alexhsu"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\pido.exe"
  WriteRegStr HKLM "${UNINST_KEY}" "UninstallString" "$INSTDIR\uninstall.exe"
  WriteRegDWORD HKLM "${UNINST_KEY}" "EstimatedSize" 133000
SectionEnd

Section "桌面快捷方式"
  CreateShortcut "$DESKTOP\pido.lnk" "$INSTDIR\pido.exe"
SectionEnd

Section "un.Install"
  Delete "$INSTDIR\pido.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\uninstall.exe"
  RMDir /r "$INSTDIR\pi-bundle"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\${APP_NAME}\pido.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\卸载 pido.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\pido.lnk"
  DeleteRegKey HKLM "${UNINST_KEY}"
  DeleteRegKey HKLM "Software\${APP_NAME}"
SectionEnd
