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
SetCompressor /SOLID lzma
Unicode true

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

Section "JIMPEE" SecMain
  SectionIn RO

  ; Close any running instance before replacing binaries
  nsExec::Exec 'taskkill /F /IM jimpee.exe'
  Sleep 400

  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\jimpee.exe"
  File "${STAGE_DIR}\jimpee_apo.dll"

  SetOutPath "$INSTDIR\driver"
  File "${STAGE_DIR}\driver\*.ps1"

  ; Registry metadata for Add/Remove Programs, auto-start & upgrades
  WriteRegStr HKCU "Software\JIMPEE" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "JIMPEE" "$\"$INSTDIR\jimpee.exe$\""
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
  nsExec::Exec 'taskkill /F /IM jimpee.exe'
  Sleep 300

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
