Unicode true
RequestExecutionLevel user
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "MUI2.nsh"

!define PRODUCT_NAME "Ruscello Download Manager"
!define MANAGED_SIDECARS "$LOCALAPPDATA\Ruscello\data\sidecars"
Name "${PRODUCT_NAME}"
OutFile "${OUT}"
InstallDir "$LOCALAPPDATA\Programs\Ruscello"
InstallDirRegKey HKCU "Software\Ruscello" "InstallDir"
SetCompressor /SOLID lzma

!define MUI_ICON "..\..\apps\gui\assets\ruscello.ico"
!define MUI_UNICON "..\..\apps\gui\assets\ruscello.ico"

!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Italian"
LangString InstallFailed ${LANG_ENGLISH} "Ruscello could not be installed. Close the application and try again."
LangString InstallFailed ${LANG_ITALIAN} "Impossibile installare Ruscello. Chiudi l’applicazione e riprova."

Var UpdateMode

Function .onInit
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} $0 "/UPDATE" $1
  ${IfNot} ${Errors}
    StrCpy $UpdateMode "yes"
  ${EndIf}

  ; The GUI must release its executable and single-instance lock before relaunch.
  ClearErrors
  ${GetOptions} $0 "/WAITPID=" $1
  ${If} $UpdateMode == "yes"
  ${AndIfNot} ${Errors}
  ${AndIf} $1 != ""
    System::Call 'kernel32::OpenProcess(i 0x100000, i 0, i r1) p .r2'
    ${If} $2 P<> 0
      System::Call 'kernel32::WaitForSingleObject(p r2, i 30000) i .r3'
      System::Call 'kernel32::CloseHandle(p r2)'
      ${If} $3 != 0
        SetErrorLevel 1
        Quit
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "${PRODUCT_NAME}"
  SetShellVarContext current
  SetOutPath "$INSTDIR"

  ; Remove staging files and stale backups from interrupted or earlier runs.
  ; Leftover .exe.old files must not block a new installation or update.
  StrCpy $0 0
cleanDesktopStaging:
  ClearErrors
  Delete "$INSTDIR\ruscello.exe.new"
  IfFileExists "$INSTDIR\ruscello.exe.new" 0 cleanHelperStaging
  IntOp $0 $0 + 1
  IntCmp $0 120 failed retryDesktopStaging failed
retryDesktopStaging:
  Sleep 250
  Goto cleanDesktopStaging

cleanHelperStaging:
  StrCpy $0 0
cleanHelperStagingLoop:
  ClearErrors
  Delete "$INSTDIR\ruscello-webview.exe.new"
  IfFileExists "$INSTDIR\ruscello-webview.exe.new" 0 cleanDesktopBackup
  IntOp $0 $0 + 1
  IntCmp $0 120 failed retryHelperStaging failed
retryHelperStaging:
  Sleep 250
  Goto cleanHelperStagingLoop

cleanDesktopBackup:
  StrCpy $0 0
cleanDesktopBackupLoop:
  ClearErrors
  Delete "$INSTDIR\ruscello.exe.old"
  IfFileExists "$INSTDIR\ruscello.exe.old" 0 cleanHelperBackup
  IntOp $0 $0 + 1
  IntCmp $0 120 failed retryDesktopBackup failed
retryDesktopBackup:
  Sleep 250
  Goto cleanDesktopBackupLoop

cleanHelperBackup:
  StrCpy $0 0
cleanHelperBackupLoop:
  ClearErrors
  Delete "$INSTDIR\ruscello-webview.exe.old"
  IfFileExists "$INSTDIR\ruscello-webview.exe.old" 0 stageFiles
  IntOp $0 $0 + 1
  IntCmp $0 120 failed retryHelperBackup failed
retryHelperBackup:
  Sleep 250
  Goto cleanHelperBackupLoop

stageFiles:
  ; Stage both files on the destination volume before changing the installation.
  SetOverwrite try
  ClearErrors
  File /oname=ruscello.exe.new "${BIN}\ruscello.exe"
  IfErrors failed
  File /oname=ruscello-webview.exe.new "${BIN}\ruscello-webview.exe"
  IfErrors failed

  StrCpy $0 0
  IfFileExists "$INSTDIR\ruscello.exe" 0 moveHelper
waitDesktop:
  ClearErrors
  Rename "$INSTDIR\ruscello.exe" "$INSTDIR\ruscello.exe.old"
  IfErrors 0 moveHelper
  IntOp $0 $0 + 1
  IntCmp $0 120 failed retryDesktopRename failed
retryDesktopRename:
  Sleep 250
  Goto waitDesktop

moveHelper:
  StrCpy $0 0
  IfFileExists "$INSTDIR\ruscello-webview.exe" 0 replace
waitHelper:
  ClearErrors
  Rename "$INSTDIR\ruscello-webview.exe" "$INSTDIR\ruscello-webview.exe.old"
  IfErrors 0 replace
  IntOp $0 $0 + 1
  IntCmp $0 120 restoreDesktop retryHelperRename restoreDesktop
retryHelperRename:
  Sleep 250
  Goto waitHelper

replace:
  ClearErrors
  Rename "$INSTDIR\ruscello-webview.exe.new" "$INSTDIR\ruscello-webview.exe"
  IfErrors restoreHelper
  Rename "$INSTDIR\ruscello.exe.new" "$INSTDIR\ruscello.exe"
  IfErrors restoreHelper

  ; Best-effort backup cleanup. An old process can keep a backup locked for a
  ; moment; the replacement is already installed, so do not fail the setup.
  ; The next installer or uninstaller removes any remaining backup.
  StrCpy $0 0
cleanupDesktopOld:
  ClearErrors
  Delete "$INSTDIR\ruscello.exe.old"
  IfFileExists "$INSTDIR\ruscello.exe.old" 0 cleanupHelperOld
  IntOp $0 $0 + 1
  IntCmp $0 20 cleanupHelperOld retryCleanupDesktopOld cleanupHelperOld
retryCleanupDesktopOld:
  Sleep 250
  Goto cleanupDesktopOld

cleanupHelperOld:
  StrCpy $0 0
cleanupHelperOldLoop:
  ClearErrors
  Delete "$INSTDIR\ruscello-webview.exe.old"
  IfFileExists "$INSTDIR\ruscello-webview.exe.old" 0 installComplete
  IntOp $0 $0 + 1
  IntCmp $0 20 installComplete retryCleanupHelperOld installComplete
retryCleanupHelperOld:
  Sleep 250
  Goto cleanupHelperOldLoop

installComplete:
  File "..\..\LICENSE"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\Ruscello" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Ruscello" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Ruscello" "DisplayIcon" "$INSTDIR\ruscello.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Ruscello" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Ruscello" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  Delete "$SMPROGRAMS\Ruscello.lnk"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}.lnk" "$INSTDIR\ruscello.exe"
  ${If} $UpdateMode == "yes"
    Exec '"$INSTDIR\ruscello.exe"'
  ${EndIf}
  Goto done

restoreHelper:
  Delete "$INSTDIR\ruscello-webview.exe"
  IfFileExists "$INSTDIR\ruscello-webview.exe.old" 0 restoreDesktop
  Rename "$INSTDIR\ruscello-webview.exe.old" "$INSTDIR\ruscello-webview.exe"
restoreDesktop:
  IfFileExists "$INSTDIR\ruscello.exe.old" 0 failed
  Rename "$INSTDIR\ruscello.exe.old" "$INSTDIR\ruscello.exe"
failed:
  Delete "$INSTDIR\ruscello.exe.new"
  Delete "$INSTDIR\ruscello-webview.exe.new"
  ${If} $UpdateMode == "yes"
    Exec '"$INSTDIR\ruscello.exe" --update-failed'
  ${Else}
    MessageBox MB_OK|MB_ICONSTOP "$(InstallFailed)" /SD IDOK
  ${EndIf}
  SetErrorLevel 1
  Quit
done:
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  Delete "$INSTDIR\ruscello.exe"
  Delete "$INSTDIR\ruscello.exe.old"
  Delete "$INSTDIR\ruscello.exe.new"
  Delete "$INSTDIR\ruscello-webview.exe"
  Delete "$INSTDIR\ruscello-webview.exe.old"
  Delete "$INSTDIR\ruscello-webview.exe.new"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\Uninstall.exe"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}.lnk"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Ruscello"
  DeleteRegKey HKCU "Software\Ruscello"

  ; Remove only sidecar binaries downloaded and managed by Ruscello.
  ; The download queue/history/settings database and custom-path or
  ; system-PATH sidecars live elsewhere and are intentionally preserved.
  Delete "${MANAGED_SIDECARS}\bin\yt-dlp.exe"
  Delete "${MANAGED_SIDECARS}\bin\ffmpeg.exe"
  Delete "${MANAGED_SIDECARS}\state.json"
  RMDir "${MANAGED_SIDECARS}\bin"
  RMDir "${MANAGED_SIDECARS}"

  RMDir "$INSTDIR"
SectionEnd
