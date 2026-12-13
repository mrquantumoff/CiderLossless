; Per-user installer for the Cider Lossless engine and plugin on Windows. Built by
; scripts/build-windows.sh: makensis -DVERSION=x.y.z -DSTAGE=<staged files> -DOUTFILE=<setup.exe>
;
; The engine is started at logon from HKCU\...\Run, the Windows counterpart of the systemd user
; service on Linux. A real Windows service would run in session 0 as another account: it would
; not reach the user's audio device or their sign-in and settings under %APPDATA%.

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user

!include "MUI2.nsh"
!include "LogicLib.nsh"

!define APP "Cider Lossless"
!define EXE "cider-lossless-engine.exe"
!define PLUGIN_ID "dev.ciderlossless.plugin"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define RUN_VALUE "CiderLosslessEngine"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\CiderLossless"

Name "${APP} ${VERSION}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\CiderLossless"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"

!define MUI_FINISHPAGE_TEXT "The engine is running and starts with Windows.$\r$\n$\r$\nRestart Cider, open Cider Lossless from Cider's main menu, download the FairPlay libraries and sign in with your Apple ID."
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Var PluginDirs

; Cider's data folder differs between builds: sh.cider.dotnet (Cider 4 on Windows), sh.cider.genten
; (its Linux app id), Cider, or C2Windows,
; under %APPDATA% or, for the Microsoft Store build, its package's LocalCache\Roaming.
; Calls the function named by $R9 with $R8 = each "<data>\plugins" folder found.
!macro ForEachCiderPluginsDir FUNC
    StrCpy $R9 0
    !insertmacro _CiderDataDir "$APPDATA" ${FUNC}
    FindFirst $R6 $R7 "$LOCALAPPDATA\Packages\*Cider*"
    ${DoWhile} $R7 != ""
        !insertmacro _CiderDataDir "$LOCALAPPDATA\Packages\$R7\LocalCache\Roaming" ${FUNC}
        FindNext $R6 $R7
    ${Loop}
    FindClose $R6
!macroend

!macro _CiderDataDir BASE FUNC
    ${If} ${FileExists} "${BASE}\sh.cider.dotnet\*.*"
        StrCpy $R8 "${BASE}\sh.cider.dotnet\plugins"
        Call ${FUNC}
    ${EndIf}
    ${If} ${FileExists} "${BASE}\sh.cider.genten\*.*"
        StrCpy $R8 "${BASE}\sh.cider.genten\plugins"
        Call ${FUNC}
    ${EndIf}
    ${If} ${FileExists} "${BASE}\Cider\*.*"
        StrCpy $R8 "${BASE}\Cider\plugins"
        Call ${FUNC}
    ${EndIf}
    ${If} ${FileExists} "${BASE}\C2Windows\*.*"
        StrCpy $R8 "${BASE}\C2Windows\plugins"
        Call ${FUNC}
    ${EndIf}
!macroend

Function InstallPluginInto
    SetOutPath "$R8\${PLUGIN_ID}"
    File "${STAGE}\cider-plugin\plugin.js"
    File "${STAGE}\cider-plugin\plugin.yml"
    StrCpy $PluginDirs "$PluginDirs$\r$\n$R8\${PLUGIN_ID}"
    IntOp $R9 $R9 + 1
FunctionEnd

Function un.RemovePluginFrom
    RMDir /r "$R8\${PLUGIN_ID}"
FunctionEnd

Function StopEngine
    nsExec::Exec 'taskkill /F /IM ${EXE}'
    Pop $0
    Sleep 500
FunctionEnd

Function un.StopEngine
    nsExec::Exec 'taskkill /F /IM ${EXE}'
    Pop $0
    Sleep 500
FunctionEnd

Section "Install"
    Call StopEngine

    SetOutPath "$INSTDIR"
    File /r /x cider-plugin "${STAGE}\*.*"
    SetOutPath "$INSTDIR\cider-plugin"
    File "${STAGE}\cider-plugin\plugin.js"
    File "${STAGE}\cider-plugin\plugin.yml"

    StrCpy $PluginDirs ""
    !insertmacro ForEachCiderPluginsDir InstallPluginInto
    ${If} $R9 == 0
        StrCpy $R8 "$APPDATA\sh.cider.dotnet\plugins"
        Call InstallPluginInto
        MessageBox MB_OK|MB_ICONINFORMATION "Cider's data folder was not found, so the plugin was put in$\r$\n$R8\${PLUGIN_ID}$\r$\n$\r$\nIf Cider does not show Cider Lossless after a restart, copy the files from$\r$\n$INSTDIR\cider-plugin$\r$\ninto a ${PLUGIN_ID} folder inside Cider's plugins folder."
    ${EndIf}
    FileOpen $0 "$INSTDIR\plugin-locations.txt" w
    FileWrite $0 "Cider Lossless plugin installed into:$PluginDirs$\r$\n"
    FileClose $0

    WriteRegStr HKCU "${RUN_KEY}" "${RUN_VALUE}" '"$INSTDIR\${EXE}"'

    CreateDirectory "$SMPROGRAMS\${APP}"
    CreateShortcut "$SMPROGRAMS\${APP}\Start ${APP} engine.lnk" "$INSTDIR\${EXE}"
    CreateShortcut "$SMPROGRAMS\${APP}\${APP} engine log.lnk" "$APPDATA\cider-lossless\engine.log"
    CreateShortcut "$SMPROGRAMS\${APP}\Uninstall ${APP}.lnk" "$INSTDIR\uninstall.exe"

    WriteUninstaller "$INSTDIR\uninstall.exe"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP}"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "CiderLossless"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
    WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1

    Exec '"$INSTDIR\${EXE}"'
SectionEnd

Section "Uninstall"
    Call un.StopEngine
    DeleteRegValue HKCU "${RUN_KEY}" "${RUN_VALUE}"
    !insertmacro ForEachCiderPluginsDir un.RemovePluginFrom
    RMDir /r "$SMPROGRAMS\${APP}"
    RMDir /r "$INSTDIR"
    DeleteRegKey HKCU "${UNINSTALL_KEY}"
    ; %APPDATA%\cider-lossless (sign-in, settings, FairPlay libraries, log) is kept, like on Linux.
SectionEnd
