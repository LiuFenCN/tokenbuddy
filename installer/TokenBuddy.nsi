; TokenBuddy Windows 安装包（NSIS 3 / Modern UI 2）
; 构建：在 installer 目录执行 makensis TokenBuddy.nsi
; 产物：dist\TokenBuddy-Setup-<版本>.exe

Unicode true
SetCompressor /SOLID lzma
SetCompressorDictSize 64

!define APP_NAME "TokenBuddy"
!define APP_VERSION "0.1.0"
!define APP_EXE "tokenbuddy.exe"
!define APP_PUBLISHER "TokenBuddy"
!define APP_KEY "Software\TokenBuddy"

Name "${APP_NAME}"
Caption "安装 ${APP_NAME}"
OutFile "..\dist\TokenBuddy-Setup-${APP_VERSION}.exe"
InstallDir "$LOCALAPPDATA\Programs\TokenBuddy"
InstallDirRegKey HKCU "${APP_KEY}" "InstallDir"
RequestExecutionLevel user
BrandingText "${APP_NAME} ${APP_VERSION}"

VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=2052 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=2052 "FileDescription" "${APP_NAME} 安装程序"
VIAddVersionKey /LANG=2052 "FileVersion" "${APP_VERSION}.0"
VIAddVersionKey /LANG=2052 "ProductVersion" "${APP_VERSION}.0"
VIAddVersionKey /LANG=2052 "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=2052 "LegalCopyright" "${APP_PUBLISHER}"

!include "MUI2.nsh"

!define MUI_ICON "..\assets\tokenbuddy.ico"
!define MUI_UNICON "..\assets\tokenbuddy.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "启动 ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

Function .onInit
  ; WebView2 是窗口运行前提。缺了不拦安装（用户可以先装程序再补运行时），
  ; 但必须明确告诉用户，而不是双击后只看到错误框。
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ReadRegStr $1 HKCU "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ReadRegStr $2 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  StrCmp $0 "" 0 webview_ok
  StrCmp $1 "" 0 webview_ok
  StrCmp $2 "" 0 webview_ok
  MessageBox MB_YESNO|MB_ICONQUESTION "未检测到 Microsoft Edge WebView2 Runtime。$\r$\n${APP_NAME} 的窗口需要它，是否现在打开下载页？" IDNO webview_ok
  ExecShell "open" "https://go.microsoft.com/fwlink/p/?LinkId=2124701"
webview_ok:
FunctionEnd

Section "TokenBuddy（必需）" SEC_MAIN
  SectionIn RO
  SetShellVarContext current

  ; 程序文件：exe 与 web/dist 并排装；程序启动时会以 exe 所在目录为工作目录。
  SetOutPath "$INSTDIR"
  File "..\target\release\${APP_EXE}"

  RMDir /r "$INSTDIR\web"
  SetOutPath "$INSTDIR\web\dist"
  File /r "..\web\dist\*.*"

  ; 用户数据目录只创建、不覆盖：重装/升级保留记忆、技能、会话和设置。
  CreateDirectory "$INSTDIR\data"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0 SW_SHOWNORMAL "" "${APP_NAME}"
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0 SW_SHOWNORMAL "" "${APP_NAME}"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\卸载 ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\uninstall.exe" 0 SW_SHOWNORMAL "" "卸载 ${APP_NAME}"

  WriteRegStr HKCU "${APP_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${APP_KEY}" "Version" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayIcon" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  Delete "$DESKTOP\${APP_NAME}.lnk"
  RMDir /r "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\${APP_EXE}"
  RMDir /r "$INSTDIR\web"
  Delete "$INSTDIR\uninstall.exe"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
  DeleteRegKey HKCU "${APP_KEY}"

  ; 只删空目录：data 里有用户的记忆、技能和会话，卸载不替用户做决定。
  RMDir "$INSTDIR"
  MessageBox MB_ICONINFORMATION "程序已卸载。$\r$\n用户数据保留在：$INSTDIR\data" 
SectionEnd
