; The shortcut asks for an observation only. No login item or server startup.
!define SVODE_CHECK_EN "$SMPROGRAMS\Check Svode Server.lnk"
!define SVODE_CHECK_RU "$SMPROGRAMS\Проверить сервер Svode.lnk"

!macro NSIS_HOOK_POSTINSTALL
  Push $0
  System::Call 'kernel32::GetUserDefaultUILanguage() i.r0'
  IntOp $0 $0 & 0x3ff
  ${If} $0 == 25
    Delete "${SVODE_CHECK_EN}"
    CreateShortcut "${SVODE_CHECK_RU}" "$INSTDIR\svode-server.exe" "--check-server" "$INSTDIR\svode-desktop.exe" 0 SW_SHOWMINIMIZED
  ${Else}
    Delete "${SVODE_CHECK_RU}"
    CreateShortcut "${SVODE_CHECK_EN}" "$INSTDIR\svode-server.exe" "--check-server" "$INSTDIR\svode-desktop.exe" 0 SW_SHOWMINIMIZED
  ${EndIf}
  Pop $0
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  Delete "${SVODE_CHECK_EN}"
  Delete "${SVODE_CHECK_RU}"
!macroend
