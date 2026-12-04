!macro NSIS_HOOK_POSTINSTALL
  ; Install MoonlightWeb silently to register the signed virtual display & service helpers under this single UAC prompt
  IfFileExists "$INSTDIR\resources\bin\moonlightweb\MoonlightWeb-installer.exe" 0 +5
    ExecWait '"$INSTDIR\resources\bin\moonlightweb\MoonlightWeb-installer.exe" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
    ; Remove MoonlightWeb standalone logon task so only HomeLook runs in the tray
    nsExec::Exec 'schtasks /End /TN "MoonlightWeb"'
    nsExec::Exec 'schtasks /Delete /TN "MoonlightWeb" /F'

  ; Add Windows Firewall allow rules for HomeLook and bundled easytier-core
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook" dir=in action=allow program="$INSTDIR\HomeLook.exe" enable=yes profile=any'
  IfFileExists "$INSTDIR\resources\bin\easytier\easytier-core.exe" 0 +3
    nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook EasyTier"'
    nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook EasyTier" dir=in action=allow program="$INSTDIR\resources\bin\easytier\easytier-core.exe" enable=yes profile=any'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec 'taskkill /IM "HomeLook.exe" /F'
  nsExec::Exec 'taskkill /IM "easytier-core.exe" /F'
  nsExec::Exec 'taskkill /IM "MoonlightWeb.exe" /F'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook"'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook EasyTier"'
!macroend
