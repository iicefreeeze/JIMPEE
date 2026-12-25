!include "MUI2.nsh"
!include "FileFunc.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.1.3"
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
; Standard (non-solid) compression: lower entropy for AV heuristics
SetCompressor zlib
Unicode true
BrandingText "JIMPEE v${APP_VERSION} - Open-Source Audio"

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\jimpee.exe"
!define MUI_FINISHPAGE_RUN_TEXT "$(STR_LAUNCH_NOW)"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "French"

LangString STR_LAUNCH_NOW ${LANG_ENGLISH} "Launch JIMPEE now"
LangString STR_LAUNCH_NOW ${LANG_FRENCH} "Lancer JIMPEE maintenant"

LangString STR_APP_RUNNING ${LANG_ENGLISH} "JIMPEE is currently running.$\n$\nPlease close it (right-click the JIMPEE tray icon > Quit), then click Retry."
LangString STR_APP_RUNNING ${LANG_FRENCH} "JIMPEE est en cours d'execution.$\n$\nFerme-le (clic droit sur l'icone JIMPEE en bas a droite > Quitter), puis clique sur Reessayer."

LangString STR_UNINSTALL_APO ${LANG_ENGLISH} "JIMPEE Direct Mic APO is currently installed on your microphone.$\n$\nRemove the Direct Mic APO and restore your original microphone settings now? (Requires administrator confirmation)"
LangString STR_UNINSTALL_APO ${LANG_FRENCH} "JIMPEE Direct Mic APO est actuellement installe sur ton microphone.$\n$\nDesinstaller Direct Mic APO et restaurer les parametres d'origine du micro maintenant ? (Confirmation administrateur requise)"

; Publisher metadata embedded in the setup .exe (visible in Properties > Details)
VIProductVersion "${APP_VERSION}.0"
VIFileVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "JIMPEE"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "JIMPEE Open-Source Audio"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "JIMPEE Audio Mixer Setup"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "Open-source - github.com/iicefreeeze/JIMPEE"
VIAddVersionKey /LANG=${LANG_ENGLISH} "Comments" "Installs JIMPEE per-user (no admin rights required)."

; Politely ask the user to quit JIMPEE if its files are in use (no forced process killing)
!macro WAIT_JIMPEE_CLOSED
  !define _ID ${__LINE__}
  retry_${_ID}:
  IfFileExists "$INSTDIR\jimpee.exe" 0 done_${_ID}
  ClearErrors
  FileOpen $0 "$INSTDIR\jimpee.exe" a
  IfErrors 0 ok_${_ID}
  MessageBox MB_RETRYCANCEL|MB_ICONINFORMATION "$(STR_APP_RUNNING)" IDRETRY retry_${_ID}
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

  ; Compute installed footprint (KB) for Windows Apps & Features
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  ; Registry metadata for Add/Remove Programs & upgrades
  WriteRegStr HKCU "Software\JIMPEE" "InstallDir" "$INSTDIR"
  ; (Start with Windows is registered by JIMPEE itself via Settings)
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "DisplayName" "JIMPEE"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "Publisher" "JIMPEE Open-Source Audio"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "URLInfoAbout" "https://github.com/iicefreeeze/JIMPEE"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "DisplayIcon" "$INSTDIR\jimpee.exe,0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\JIMPEE" "EstimatedSize" "$0"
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

  ; Cleanly detach Direct Mic APO before deleting uninstall_mic_apo.ps1
  IfFileExists "$INSTDIR\driver\uninstall_mic_apo.ps1" 0 skip_apo_uninstall
  ExpandEnvStrings $1 "%ProgramData%\JIMPEE\apo_backup.json"
  IfFileExists "$1" prompt_apo_uninstall 0
  IfFileExists "$PROGRAMFILES64\JIMPEE\jimpee_apo.dll" prompt_apo_uninstall skip_apo_uninstall
  prompt_apo_uninstall:
  MessageBox MB_YESNO|MB_ICONQUESTION "$(STR_UNINSTALL_APO)" IDNO skip_apo_uninstall
  ; Prefer Sysnative PowerShell so 32-bit NSIS uninstallers invoke native 64-bit PowerShell (avoiding WOW64 registry/ProgramFiles redirection)
  StrCpy $3 "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe"
  IfFileExists "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" 0 +2
  StrCpy $3 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
  ExecWait '"$3" -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\driver\uninstall_mic_apo.ps1"'
  skip_apo_uninstall:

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
