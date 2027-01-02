; Per-user installer for Siphon, built by makensis on Linux.
;
;   nix/windows-installer.nix, which runs makensis with
;   -DVERSION=... -DPAYLOAD=... -DMANIFEST=... -DVCREDIST=... -DVCRT_MINOR=...
;   -DOUTFILE=...
;
; With -DDEV it installs Siphon Dev instead: a build with the debug app id, which
; lives beside Siphon and shares nothing with it. Setup and uninstall close
; processes by the name of their exe, so Siphon Dev's exes have names of their
; own: neither installer may ever close, replace or remove the other app.
;
; The script is deliberately small: no registry beyond the two keys the updater
; and Apps & features need, no services, no machine-wide state. Everything
; lives under %LOCALAPPDATA%\Programs\Siphon, and the daemon keeps its data in
; %LOCALAPPDATA%\com.iken.siphon (com.iken.siphon.debug for Siphon Dev), which
; uninstall leaves alone.
;
; Silent install (`/S`) is the update hand-off. The updater also passes
; `/RESTART`, and Siphon is then open at the end, also when the install fails. A
; bare `/S` stays headless.
;
; The new files are unpacked beside the old ones while Siphon still runs. Setup
; then closes it and moves them into place, and moves the old ones back when that
; fails. So an install that fails leaves the old version as it was.

Unicode true
; Whether the updater started this setup, whether setup closed the old version,
; and whether files are being moved.
Var Restart
Var Closed
Var Moving
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "TextFunc.nsh"

!ifndef VERSION
  !error "VERSION is not defined (pass -DVERSION=<x.y.z>)"
!endif
!ifndef PAYLOAD
  !error "PAYLOAD is not defined (pass -DPAYLOAD=<staged dir>)"
!endif
!ifndef OUTFILE
  !define OUTFILE "siphon-${VERSION}-x64-setup.exe"
!endif
!ifndef VCREDIST
  !error "VCREDIST is not defined (pass -DVCREDIST=<path to vcredist.ps1>)"
!endif

!ifndef MANIFEST
  !error "MANIFEST is not defined (pass -DMANIFEST=<the payload's file names, one per line>)"
!endif
!ifndef VCRT_MINOR
  !error "VCRT_MINOR is not defined (pass -DVCRT_MINOR=<the 14.x toolset's x>)"
!endif

; TOAST_ID is `AUMID` in crates/ui/src/notify.rs.
!ifdef DEV
  !define APP_NAME "Siphon Dev"
  !define APP_EXE "siphon-dev.exe"
  !define DAEMON_EXE "siphon-dev-daemon.exe"
  !define MANIFEST_NAME "siphon-dev-files.txt"
  !define TOAST_ID "twitch-siphon-dev"
!else
  !define APP_NAME "Siphon"
  !define APP_EXE "siphon.exe"
  !define DAEMON_EXE "siphon-daemon.exe"
  !define MANIFEST_NAME "siphon-files.txt"
  !define TOAST_ID "twitch-siphon"
!endif
!define PUBLISHER "Ozeniken"
; update.rs reads InstallDir from here to tell an install from a portable copy.
!define REG_KEY "Software\Ozeniken\${APP_NAME}"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
; The new files before they are moved, and the old ones in `old` until all are.
!define STAGE "$INSTDIR\setup-files.tmp"
; MANIFEST_NAME is installed beside the payload, naming every file of it. Upgrades and the
; uninstaller delete what it lists and nothing else: the folder is the user's
; choice, so anything in it may be theirs.

Name "${APP_NAME} ${VERSION}"
Caption "${APP_NAME} ${VERSION} Setup"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "${REG_KEY}" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
SetCompressorDictSize 64
BrandingText "${APP_NAME} ${VERSION}"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "CompanyName" "${PUBLISHER}"
VIAddVersionKey "FileDescription" "${APP_NAME} installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "MIT OR Apache-2.0"

!define MUI_ICON "../crates/ui/icons/icon.ico"
!define MUI_UNICON "../crates/ui/icons/icon.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Both processes must be gone before their exes are replaced. A running exe
; cannot be overwritten on Windows; the installer is the one place that can
; close them without asking the app to cooperate.
!macro CloseSiphon
  nsExec::Exec '"$SYSDIR\taskkill.exe" /IM "${APP_EXE}" /F'
  Pop $0
  nsExec::Exec '"$SYSDIR\taskkill.exe" /IM "${DAEMON_EXE}" /F'
  Pop $0
!macroend

; taskkill returns before a process has released its files, and a scanner can
; hold an exe a little longer. Leaves 0 in $0 once both exes can be opened for
; writing, 1 when ten seconds were not enough. The DLLs need no check of their
; own: only these two processes load them.
!macro DefineWaitForFiles un
  Function ${un}WaitForFiles
    StrCpy $1 0
    ${Do}
      StrCpy $0 0
      ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
        ClearErrors
        FileOpen $2 "$INSTDIR\${APP_EXE}" a
        ${If} ${Errors}
          StrCpy $0 1
        ${Else}
          FileClose $2
        ${EndIf}
      ${EndIf}
      ${If} ${FileExists} "$INSTDIR\${DAEMON_EXE}"
        ClearErrors
        FileOpen $2 "$INSTDIR\${DAEMON_EXE}" a
        ${If} ${Errors}
          StrCpy $0 1
        ${Else}
          FileClose $2
        ${EndIf}
      ${EndIf}
      ${If} $0 == 0
      ${OrIf} $1 >= 50
        ${Break}
      ${EndIf}
      IntOp $1 $1 + 1
      Sleep 200
    ${Loop}
  FunctionEnd
!macroend
!insertmacro DefineWaitForFiles ""
!insertmacro DefineWaitForFiles "un."

; Reads one line of a manifest into `out`, without its line ending. Empty at the
; end of the file.
!macro ReadName handle out
  ClearErrors
  FileRead ${handle} ${out}
  ${If} ${Errors}
    StrCpy ${out} ""
  ${Else}
    ${TrimNewLines} ${out} ${out}
  ${EndIf}
!macroend

; Deletes the files the previous version's manifest ($PLUGINSDIR\old-files.txt)
; lists and the one just installed does not.
Function RemoveStaleFiles
  FileOpen $2 "$PLUGINSDIR\old-files.txt" r
  ${If} ${Errors}
    Return
  ${EndIf}
  ${Do}
    !insertmacro ReadName $2 $3
    ${If} $3 == ""
      ${Break}
    ${EndIf}
    StrCpy $5 0
    FileOpen $4 "$INSTDIR\${MANIFEST_NAME}" r
    ${Do}
      !insertmacro ReadName $4 $6
      ${If} $6 == ""
        ${Break}
      ${EndIf}
      ${If} $6 == $3
        StrCpy $5 1
        ${Break}
      ${EndIf}
    ${Loop}
    FileClose $4
    ${If} $5 == 0
      Delete "$INSTDIR\$3"
    ${EndIf}
  ${Loop}
  FileClose $2
FunctionEnd

; Moves `from` to `to`, and tries for ten seconds: a scanner can hold a file. Leaves
; 0 in $0 when it worked.
!macro Move from to
  StrCpy $1 0
  ${Do}
    StrCpy $0 0
    ClearErrors
    Rename "${from}" "${to}"
    ${If} ${Errors}
      StrCpy $0 1
    ${EndIf}
    ${If} $0 == 0
    ${OrIf} $1 >= 50
      ${Break}
    ${EndIf}
    IntOp $1 $1 + 1
    Sleep 200
  ${Loop}
!macroend

; Moves the new files into place, and the old ones out of it. Leaves 0 in $0 when
; all of it worked.
Function MoveFiles
  CreateDirectory "${STAGE}\old"
  FileOpen $2 "$PLUGINSDIR\new-files.txt" r
  ${Do}
    !insertmacro ReadName $2 $3
    StrCpy $0 0
    ${If} $3 == ""
      ${Break}
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\$3"
      !insertmacro Move "$INSTDIR\$3" "${STAGE}\old\$3"
      ${If} $0 != 0
        ${Break}
      ${EndIf}
    ${EndIf}
    !insertmacro Move "${STAGE}\$3" "$INSTDIR\$3"
    ${If} $0 != 0
      ${Break}
    ${EndIf}
  ${Loop}
  FileClose $2
FunctionEnd

; Undoes what `MoveFiles` did so far.
Function PutBack
  FileOpen $2 "$PLUGINSDIR\new-files.txt" r
  ${Do}
    !insertmacro ReadName $2 $3
    ${If} $3 == ""
      ${Break}
    ${EndIf}
    ${If} ${FileExists} "${STAGE}\old\$3"
      Delete "$INSTDIR\$3"
      !insertmacro Move "${STAGE}\old\$3" "$INSTDIR\$3"
    ${ElseIfNot} ${FileExists} "${STAGE}\$3"
      Delete "$INSTDIR\$3"
    ${EndIf}
  ${Loop}
  FileClose $2
FunctionEnd

; Runs after every failure, in this script or in NSIS itself (a full disk). The
; old version is complete again after it, and open if the updater started this.
Function .onInstFailed
  SetOutPath "$TEMP"
  ${If} $Moving == 1
    Call PutBack
  ${EndIf}
  ; Files that could not go back stay where somebody can find them.
  ${IfNot} ${FileExists} "${STAGE}\old\*.*"
    RMDir /r "${STAGE}"
  ${Else}
    RMDir "${STAGE}\old"
    ${IfNot} ${FileExists} "${STAGE}\old\*.*"
      RMDir /r "${STAGE}"
    ${EndIf}
  ${EndIf}
  ${If} $Restart == 1
    ; A daemon that still runs is the updater's own, and it reports the failure.
    ; The updater of versions up to 1.1.0 ended it, so open the window again,
    ; which brings one back.
    ${If} $Closed == 0
      ClearErrors
      FileOpen $2 "$INSTDIR\${DAEMON_EXE}" a
      ${IfNot} ${Errors}
        FileClose $2
        !insertmacro CloseSiphon
        StrCpy $Closed 1
      ${EndIf}
    ${EndIf}
    ${If} $Closed == 1
      Exec '"$INSTDIR\${APP_EXE}"'
    ${EndIf}
  ${EndIf}
FunctionEnd

; A folder that already holds something other than this app gets a subfolder
; named after it, so a README.md in it is not replaced by ours. Any one of our files
; marks an install: a scanner may have taken one of the exes.
Function PickInstallDir
  ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
  ${OrIf} ${FileExists} "$INSTDIR\${DAEMON_EXE}"
  ${OrIf} ${FileExists} "$INSTDIR\${MANIFEST_NAME}"
    Return
  ${EndIf}
  ${DirState} "$INSTDIR" $0
  ${If} $0 == 1
    StrCpy $INSTDIR "$INSTDIR\${APP_NAME}"
  ${EndIf}
FunctionEnd

; The binaries use the dynamic CRT: the UCRT ships with Windows 10/11, and the
; VCRuntime/C++ runtime comes from the VC++ redistributable. When that is
; missing or older than the toolset the binaries were built with, install
; Microsoft's copy (one UAC prompt) instead of letting the app fail at launch
; with a missing or outdated MSVCP140.dll.
Function EnsureVCRuntime
  SetRegView 64
  ReadRegDWORD $0 HKLM "SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64" "Installed"
  ReadRegDWORD $1 HKLM "SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64" "Minor"
  SetRegView 32
  ${If} $0 == 1
  ${AndIf} $1 >= ${VCRT_MINOR}
    Return
  ${EndIf}

  DetailPrint "Microsoft Visual C++ runtime missing or too old; installing it"
  InitPluginsDir
  File /oname=$PLUGINSDIR\vcredist.ps1 "${VCREDIST}"
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$PLUGINSDIR\vcredist.ps1"'
  Pop $0
  ${If} $0 == "0"
  ${OrIf} $0 == "3010"
    Return
  ${EndIf}

  DetailPrint "Visual C++ runtime install failed ($0)"
  ; The old version works without it, and the new one may not.
  ${If} $Restart == 1
    Abort "${APP_NAME} needs a newer Visual C++ runtime."
  ${EndIf}
  IfSilent +2
  MessageBox MB_ICONEXCLAMATION|MB_OK "${APP_NAME} needs the Microsoft Visual C++ v14 Redistributable (x64), 14.${VCRT_MINOR} or newer. Install it from https://aka.ms/vc14/vc_redist.x64.exe, then run this installer again."
FunctionEnd

Section "${APP_NAME}" SecMain
  SetShellVarContext current

  ; The updater's hand-off. GetOptions sets the error flag when the switch is
  ; absent. A plain `/S` install must not start the app by itself.
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/RESTART" $R1
  ${If} ${Errors}
    StrCpy $Restart 0
  ${Else}
    StrCpy $Restart 1
  ${EndIf}
  StrCpy $Closed 0
  StrCpy $Moving 0

  ; What can take long or fail comes first, while the old version still runs.
  Call PickInstallDir
  Call EnsureVCRuntime
  InitPluginsDir
  RMDir /r "${STAGE}"
  SetOutPath "${STAGE}"
  ClearErrors
  File /r "${PAYLOAD}/*"
  File "/oname=${MANIFEST_NAME}" "${MANIFEST}"
  WriteUninstaller "${STAGE}\uninstall.exe"
  CopyFiles /SILENT "${STAGE}\${MANIFEST_NAME}" "$PLUGINSDIR\new-files.txt"
  FileOpen $2 "$PLUGINSDIR\new-files.txt" a
  FileSeek $2 0 END
  FileWrite $2 "${MANIFEST_NAME}$\r$\nuninstall.exe$\r$\n"
  FileClose $2
  ${If} ${FileExists} "$INSTDIR\${MANIFEST_NAME}"
    CopyFiles /SILENT "$INSTDIR\${MANIFEST_NAME}" "$PLUGINSDIR\old-files.txt"
  ${EndIf}
  ${If} ${Errors}
    Abort "Could not write ${APP_NAME}'s files to $INSTDIR. Free some disk space or check the folder, then run this installer again."
  ${EndIf}
  ; Windows keeps a folder that is somebody's current one.
  SetOutPath "$INSTDIR"

  StrCpy $Closed 1
  !insertmacro CloseSiphon
  Call WaitForFiles
  ${If} $0 != 0
    Abort "${APP_NAME}'s files are in use. Close ${APP_NAME} and run this installer again."
  ${EndIf}

  ; The registry says further down that this version is installed, so a file that
  ; cannot be moved stops here.
  StrCpy $Moving 1
  Call MoveFiles
  ${If} $0 != 0
    Abort "Could not replace ${APP_NAME}'s files in $INSTDIR. Close what uses them, then run this installer again."
  ${EndIf}
  StrCpy $Moving 0
  RMDir /r "${STAGE}"
  Call RemoveStaleFiles

  ReadRegStr $R2 HKCU "${REG_KEY}" "InstallDir"
  WriteRegStr HKCU "${REG_KEY}" "InstallDir" "$INSTDIR"

  ; Autostart is the whole launch model: the window comes up at sign-in, into
  ; the tray, and starts the daemon itself when the admin port is idle. There is
  ; no service and nothing runs while the user is logged out.
  ; Written on a first install or when the folder moved, so an update does not
  ; bring back a value the user deleted. Siphon Dev only runs when it is opened.
  !ifndef DEV
    ${If} $R2 != $INSTDIR
      WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${APP_NAME}" '"$INSTDIR\${APP_EXE}" --minimized'
    ${EndIf}
  !endif

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall.lnk" "$INSTDIR\uninstall.exe"

  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"

  ; An interactive install already offers this on the finish page; in silent
  ; mode that page never runs, so the update hand-off does the reopen here.
  ${If} $Restart == 1
    Exec '"$INSTDIR\${APP_EXE}"'
  ${EndIf}
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  !insertmacro CloseSiphon
  Call un.WaitForFiles
  ${If} $0 != 0
    Abort "${APP_NAME}'s files are in use. Close ${APP_NAME} and run the uninstaller again."
  ${EndIf}

  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  ; Our own files only, then the folder if that left it empty. Config, logs and
  ; recordings stay in the data folder for a reinstall to pick up.
  FileOpen $2 "$INSTDIR\${MANIFEST_NAME}" r
  ${IfNot} ${Errors}
    ${Do}
      !insertmacro ReadName $2 $3
      ${If} $3 == ""
        ${Break}
      ${EndIf}
      Delete "$INSTDIR\$3"
    ${Loop}
    FileClose $2
  ${EndIf}
  Delete "$INSTDIR\${MANIFEST_NAME}"
  Delete "$INSTDIR\uninstall.exe"
  RMDir /r "${STAGE}"
  RMDir "$INSTDIR"

  ; The toast registration and icon `notify::register_aumid` writes.
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\${TOAST_ID}"
  Delete "$TEMP\${TOAST_ID}-icon.png"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${APP_NAME}"
  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${REG_KEY}"
SectionEnd
