!include "MUI2.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.1.0"
!endif
!ifndef STAGE_DIR
  !define STAGE_DIR "..\release\stage"
!endif
!ifndef ICON_PATH
  !define ICON_PATH "..\crates\jimpee-app\assets\jimpee.ico"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\release\JIMPEE-Setup-v${APP_VERSION}.exe"
!endif

Name "JIMPEE v${APP_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\JIMPEE\app"
InstallDirRegKey HKCU "Software\JIMPEE" "InstallDir"
RequestExecutionLevel user
; Standard (non-solid) compression: less "packed payload" entropy for AV heuristics
SetCompressor zlib
Unicode true
BrandingText "JIMPEE v${APP_VERSION} - Open-Source Audio"

; Publisher metadata embedded in the setup .exe (visible in Properties > Details)
VIProductVersion "${APP_VERSION}.0"
VIFileVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=1036 "ProductName" "JIMPEE"
VIAddVersionKey /LANG=1036 "CompanyName" "JIMPEE Open-Source Audio"
VIAddVersionKey /LANG=1036 "FileDescription" "JIMPEE Audio Mixer Setup"
VIAddVersionKey /LANG=1036 "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1036 "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1036 "LegalCopyright" "Open-source - github.com/iicefreeeze/JIMPEE"
VIAddVersionKey /LANG=1036 "Comments" "Installs JIMPEE per-user (no admin rights)."

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\jimpee.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Lancer JIMPEE maintenant"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "French"

; Politely ask the user to quit JIMPEE if its files are in use (no forced process killing)
!macro WAIT_JIMPEE_CLOSED
  !define _ID ${__LINE__}
  retry_${_ID}:
  IfFileExists "$INSTDIR\jimpee.exe" 0 done_${_ID}
  ClearErrors
  FileOpen $0 "$INSTDIR\jimpee.exe" a
  IfErrors 0 ok_${_ID}
  MessageBox MB_RETRYCANCEL|MB_ICONINFORMATION "JIMPEE est en cours d'execution.$\n$\nFerme-le (clic droit sur l'icone JIMPEE en bas a droite > Quitter), puis clique sur Reessayer." IDRETRY retry_${_ID}
  Abort
  ok_${_ID}:
  FileClose $0
  done_${_ID}:
  !undef _ID
!macroend

Section "JIMPEE" SecMain
  SectionIn RO

  !insertmacro WAIT_JIMPEE_CLOSED

  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\jimpee.exe"
  File "${STAGE_DIR}\jimpee_apo.dll"

  SetOutPath "$INSTDIR\driver"
  File "${STAGE_DIR}\driver\*.ps1"

  ; Registry metadata for Add/Remove Programs, auto-start & upgrades
  WriteRegStr HKCU "Software\JIMPEE" "InstallDir" "$INSTDIR"
  ; (Start with Windows is registered by JIMPEE itself on first launch, toggle in Settings)
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "DisplayName" "JIMPEE"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "Publisher" "JIMPEE"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "DisplayIcon" "$INSTDIR\jimpee.exe,0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "NoRepair" 1

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Desktop & Start Menu shortcuts
  SetOutPath "$INSTDIR"
  CreateShortCut "$DESKTOP\JIMPEE.lnk" "$INSTDIR\jimpee.exe" "" "$INSTDIR\jimpee.exe" 0
  CreateShortCut "$SMPROGRAMS\JIMPEE.lnk" "$INSTDIR\jimpee.exe" "" "$INSTDIR\jimpee.exe" 0
SectionEnd

Section "Uninstall"
  !insertmacro WAIT_JIMPEE_CLOSED

  Delete "$DESKTOP\JIMPEE.lnk"
  Delete "$SMPROGRAMS\JIMPEE.lnk"

  Delete "$INSTDIR\jimpee.exe"
  Delete "$INSTDIR\jimpee_apo.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /r "$INSTDIR\driver"
  RMDir "$INSTDIR"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "JIMPEE"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE"
  DeleteRegKey HKCU "Software\JIMPEE"
SectionEnd
