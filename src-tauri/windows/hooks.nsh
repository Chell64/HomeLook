!macro NSIS_HOOK_POSTINSTALL
  ; Stop running instances cleanly on upgrade so binaries and configs update safely
  nsExec::Exec 'taskkill /IM "homelook.exe" /F'
  nsExec::Exec 'taskkill /IM "HomeLook.exe" /F'
  nsExec::Exec 'taskkill /IM "easytier-core.exe" /F'
  nsExec::Exec 'taskkill /IM "MoonlightWeb.exe" /F'

  ; Install MoonlightWeb silently to register signed virtual display & HID drivers under one UAC prompt
  IfFileExists "$INSTDIR\resources\bin\moonlightweb\MoonlightWeb-installer.exe" 0 hl_post_mw_done
    ExecWait '"$INSTDIR\resources\bin\moonlightweb\MoonlightWeb-installer.exe" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
    ; Remove standalone MoonlightWeb logon task and stop auto-launched instance so HomeLook manages it
    nsExec::Exec 'schtasks /End /TN "MoonlightWeb"'
    nsExec::Exec 'schtasks /Delete /TN "MoonlightWeb" /F'
    nsExec::Exec 'taskkill /IM "MoonlightWeb.exe" /F'
  hl_post_mw_done:

  ; Ensure MoonlightWeb provisioning.json pre-authorizes Internet Web Access
  IfFileExists "$PROGRAMFILES64\MoonlightWeb\MoonlightWeb.exe" 0 hl_post_prov_check32
    IfFileExists "$PROGRAMFILES64\MoonlightWeb\provisioning.json" hl_post_prov_done
      FileOpen $0 "$PROGRAMFILES64\MoonlightWeb\provisioning.json" w
      FileWrite $0 '{"internet_access_authorized":true,"consent_message":"Authorized by HomeLook installer"}'
      FileClose $0
      Goto hl_post_prov_done
  hl_post_prov_check32:
  IfFileExists "$PROGRAMFILES\MoonlightWeb\MoonlightWeb.exe" 0 hl_post_prov_done
    IfFileExists "$PROGRAMFILES\MoonlightWeb\provisioning.json" hl_post_prov_done
      FileOpen $0 "$PROGRAMFILES\MoonlightWeb\provisioning.json" w
      FileWrite $0 '{"internet_access_authorized":true,"consent_message":"Authorized by HomeLook installer"}'
      FileClose $0
  hl_post_prov_done:

  ; Add Windows Firewall allow rules for HomeLook, EasyTier, and MoonlightWeb (WebRTC UDP 48550+ & HTTPS 48443)
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook"'
  IfFileExists "$INSTDIR\homelook.exe" 0 hl_post_fw_app_alt
    nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook" dir=in action=allow program="$INSTDIR\homelook.exe" enable=yes profile=any'
    Goto hl_post_fw_app_done
  hl_post_fw_app_alt:
  IfFileExists "$INSTDIR\HomeLook.exe" 0 hl_post_fw_app_done
    nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook" dir=in action=allow program="$INSTDIR\HomeLook.exe" enable=yes profile=any'
  hl_post_fw_app_done:

  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook EasyTier"'
  IfFileExists "$INSTDIR\resources\bin\easytier\easytier-core.exe" 0 hl_post_fw_et_done
    nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook EasyTier" dir=in action=allow program="$INSTDIR\resources\bin\easytier\easytier-core.exe" enable=yes profile=any'
  hl_post_fw_et_done:

  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook Web Engine"'
  IfFileExists "$PROGRAMFILES64\MoonlightWeb\MoonlightWeb.exe" 0 hl_post_fw_mw32
    nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook Web Engine" dir=in action=allow program="$PROGRAMFILES64\MoonlightWeb\MoonlightWeb.exe" enable=yes profile=any'
    Goto hl_post_fw_mw_done
  hl_post_fw_mw32:
  IfFileExists "$PROGRAMFILES\MoonlightWeb\MoonlightWeb.exe" 0 hl_post_fw_mw_done
    nsExec::Exec 'netsh advfirewall firewall add rule name="HomeLook Web Engine" dir=in action=allow program="$PROGRAMFILES\MoonlightWeb\MoonlightWeb.exe" enable=yes profile=any'
  hl_post_fw_mw_done:
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec 'taskkill /IM "homelook.exe" /F'
  nsExec::Exec 'taskkill /IM "HomeLook.exe" /F'
  nsExec::Exec 'taskkill /IM "easytier-core.exe" /F'
  nsExec::Exec 'taskkill /IM "MoonlightWeb.exe" /F'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook"'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook EasyTier"'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook Web Engine"'
!macroend
