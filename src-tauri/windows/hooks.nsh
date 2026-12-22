!include LogicLib.nsh
!include StrFunc.nsh
${Using:StrFunc} StrStr
${Using:StrFunc} UnStrStr

; Pass the path as data so spaces and PowerShell metacharacters stay literal.
; A shared MoonlightWeb install is ours only with HomeLook's --config argument.
!macro HomeLookStopManagedProcess image subdir
  Push $0
  StrCpy $0 "$INSTDIR\resources\bin\${subdir}${image}"
  System::Call 'kernel32::SetEnvironmentVariableW(w "HOMELOOK_NSIS_EXE", w r0) i.r0'
  ${If} $0 != 0
    nsExec::Exec `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "\
      $$ErrorActionPreference = 'Stop'; \
      $$config = '[\\/]io\.homelook\.app[\\/]moonlightweb[\\/]settings\.json'; \
      $$arg = '(?:^|\s)--config(?:\s+|=)(?:\x22[^\x22]*' + $$config + '\x22|[^\s\x22]*' + $$config + ')(?:\s|\z)'; \
      Get-CimInstance Win32_Process -Filter 'Name = ''${image}''' | Where-Object { \
        $$_.ExecutablePath -eq $$env:HOMELOOK_NSIS_EXE -or \
        ($$_.Name -eq 'MoonlightWeb.exe' -and $$_.CommandLine -match $$arg) \
      } | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force }"`
    Pop $0
    System::Call 'kernel32::SetEnvironmentVariableW(w "HOMELOOK_NSIS_EXE", p 0)'
    ${If} $0 != 0
      DetailPrint "Warning: Could not complete scoped cleanup of ${image} (PowerShell exit code $0)."
    ${EndIf}
  ${Else}
    DetailPrint "Warning: Could not pass the HomeLook path for ${image} cleanup."
  ${EndIf}
  Pop $0
!macroend

!macro HomeLookWaitForVddStop phase
  Push $0
  Push $1
  Push $2
  ; Allow 22 seconds for MttVDD teardown and XML restoration.
  StrCpy $2 44
  hl_${phase}_vdd_query:
    nsExec::ExecToStack 'sc query HomeLookVddService'
    Pop $0
    Pop $1
    ; ERROR_SERVICE_DOES_NOT_EXIST
    StrCmp $0 "1060" hl_${phase}_vdd_wait_done
    StrCmp $0 "0" 0 hl_${phase}_vdd_wait
    !if "${phase}" == "uninstall"
      ${UnStrStr} $1 $1 "STOPPED"
    !else
      ${StrStr} $1 $1 "STOPPED"
    !endif
    StrCmp $1 "" 0 hl_${phase}_vdd_wait_done
  hl_${phase}_vdd_wait:
    StrCmp $2 "0" hl_${phase}_vdd_timeout
    Sleep 500
    IntOp $2 $2 - 1
    Goto hl_${phase}_vdd_query
  hl_${phase}_vdd_timeout:
    DetailPrint "Timed out waiting for HomeLookVddService to stop."
    !insertmacro HomeLookStopManagedProcess "homelook-vdd-service.exe" ""
  hl_${phase}_vdd_wait_done:
    Pop $2
    Pop $1
    Pop $0
!macroend

!macro HomeLookWaitForMoonlightWorkerStop phase
  Push $0
  Push $1
  Push $2
  StrCpy $2 30
  hl_${phase}_mw_query:
    nsExec::ExecToStack 'sc query "MoonlightWeb Worker"'
    Pop $0
    Pop $1
    ; ERROR_SERVICE_DOES_NOT_EXIST
    StrCmp $0 "1060" hl_${phase}_mw_wait_done
    StrCmp $0 "0" 0 hl_${phase}_mw_wait
    !if "${phase}" == "uninstall"
      ${UnStrStr} $1 $1 "STOPPED"
    !else
      ${StrStr} $1 $1 "STOPPED"
    !endif
    StrCmp $1 "" 0 hl_${phase}_mw_wait_done
  hl_${phase}_mw_wait:
    StrCmp $2 "0" hl_${phase}_mw_timeout
    Sleep 500
    IntOp $2 $2 - 1
    Goto hl_${phase}_mw_query
  hl_${phase}_mw_timeout:
    DetailPrint "Timed out waiting for MoonlightWeb Worker to stop."
  hl_${phase}_mw_wait_done:
    Pop $2
    Pop $1
    Pop $0
!macroend

!macro HomeLookStopProcesses phase
  Push $0
  ; Windows image names are case-insensitive. Stop the parent before its children.
  nsExec::Exec 'taskkill /IM "homelook.exe" /F'
  Pop $0
  nsExec::Exec 'sc stop HomeLookVddService'
  Pop $0
  !insertmacro HomeLookWaitForVddStop ${phase}
  nsExec::Exec 'sc stop "MoonlightWeb Worker"'
  Pop $0
  !insertmacro HomeLookWaitForMoonlightWorkerStop ${phase}
  !insertmacro HomeLookStopManagedProcess "easytier-core.exe" "easytier\"
  !insertmacro HomeLookStopManagedProcess "MoonlightWeb.exe" "moonlightweb\"
  Pop $0
!macroend

!macro NSIS_HOOK_PREINSTALL
  ; Unlock bundled executables before an upgrade copies resources.
  !insertmacro HomeLookStopProcesses pre
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Replace the service registration and allow authenticated users to start and stop it
  Push $0
  Push $1
  nsExec::Exec 'sc stop HomeLookVddService'
  Pop $0
  !insertmacro HomeLookWaitForVddStop post
  nsExec::Exec 'sc delete HomeLookVddService'
  Pop $0
  IfFileExists "$INSTDIR\resources\bin\homelook-vdd-service.exe" 0 hl_post_vdd_done
    StrCpy $1 0
  hl_post_vdd_create:
    nsExec::Exec 'sc create HomeLookVddService binPath= "\"$INSTDIR\resources\bin\homelook-vdd-service.exe\"" start= demand DisplayName= "HomeLook Virtual Display Service"'
    Pop $0
    StrCmp $0 "0" hl_post_vdd_set_permissions
    ; Retry ERROR_SERVICE_MARKED_FOR_DELETE once.
    StrCmp $0 "1072" 0 hl_post_vdd_create_failed
    StrCmp $1 "0" 0 hl_post_vdd_create_failed
    StrCpy $1 1
    Sleep 1000
    Goto hl_post_vdd_create
  hl_post_vdd_create_failed:
    StrCpy $1 "Could not create HomeLookVddService"
    Goto hl_post_vdd_abort
  hl_post_vdd_set_permissions:
    nsExec::Exec 'sc sdset HomeLookVddService "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)(A;;RPWPLC;;;AU)"'
    Pop $0
    StrCmp $0 "0" hl_post_vdd_done
    StrCpy $1 "Could not set permissions for HomeLookVddService"
  hl_post_vdd_abort:
    DetailPrint "$1 (sc exit code $0)."
    MessageBox MB_ICONEXCLAMATION "$1 (sc exit code $0)." /SD IDOK
    Pop $1
    Pop $0
    Abort
  hl_post_vdd_done:
  Pop $1
  Pop $0

  ; Pre-provision MttVDD config directory, VDDPATH registry value, and LOCAL SERVICE ACL under the single installer UAC
  CreateDirectory "C:\VirtualDisplayDriver"
  WriteRegStr HKLM "SOFTWARE\MikeTheTech\VirtualDisplayDriver" "VDDPATH" "C:\VirtualDisplayDriver"
  nsExec::Exec 'icacls "C:\VirtualDisplayDriver" /grant "*S-1-5-19:(OI)(CI)M"'
  Pop $0

  ; Install MoonlightWeb silently to register signed virtual display & HID drivers under one UAC prompt
  IfFileExists "$INSTDIR\resources\bin\moonlightweb\MoonlightWeb-installer.exe" 0 hl_post_mw_done
    ExecWait '"$INSTDIR\resources\bin\moonlightweb\MoonlightWeb-installer.exe" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
    ; Remove standalone MoonlightWeb logon task and stop auto-launched instance so HomeLook manages it
    Push $0
    nsExec::Exec 'schtasks /End /TN "MoonlightWeb"'
    Pop $0
    nsExec::Exec 'schtasks /Delete /TN "MoonlightWeb" /F'
    Pop $0
    nsExec::Exec 'sc stop "MoonlightWeb Worker"'
    Pop $0
    !insertmacro HomeLookWaitForMoonlightWorkerStop post
    !insertmacro HomeLookStopManagedProcess "MoonlightWeb.exe" "moonlightweb\"
    nsExec::Exec 'sc query "MoonlightWeb Worker"'
    Pop $0
    StrCmp $0 "1060" 0 hl_post_mw_config
    DetailPrint "Warning: MoonlightWeb Worker service is missing after running the bundled MoonlightWeb installer (sc query exit code $0)."
    Goto hl_post_mw_cleanup
  hl_post_mw_config:
    nsExec::Exec 'sc config "MoonlightWeb Worker" start= demand'
    Pop $0
    StrCmp $0 "0" hl_post_mw_set_permissions
    DetailPrint "Warning: Could not configure MoonlightWeb Worker for manual startup (sc config exit code $0)."
  hl_post_mw_set_permissions:
    nsExec::Exec 'sc sdset "MoonlightWeb Worker" "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)(A;;RPWPLC;;;AU)"'
    Pop $0
    StrCmp $0 "0" hl_post_mw_cleanup
    DetailPrint "Warning: Could not set the service ACL for MoonlightWeb Worker (sc sdset exit code $0)."
  hl_post_mw_cleanup:
    Pop $0
    Delete "$DESKTOP\MoonlightWeb.lnk"
    Delete "$DESKTOP\MoonlightWeb.url"
    Delete "$COMMONDESKTOP\MoonlightWeb.lnk"
    Delete "$COMMONDESKTOP\MoonlightWeb.url"
    RMDir /r "$SMPROGRAMS\MoonlightWeb"
  hl_post_mw_done:

  ; Disable standalone Internet Web Access auto-provisioning so MoonlightWeb runs purely as local core
  IfFileExists "$PROGRAMFILES64\MoonlightWeb\MoonlightWeb.exe" 0 hl_post_prov_check32
    FileOpen $0 "$PROGRAMFILES64\MoonlightWeb\provisioning.json" w
    FileWrite $0 '{"internet_access_authorized":false}'
    FileClose $0
    Goto hl_post_prov_done
  hl_post_prov_check32:
  IfFileExists "$PROGRAMFILES\MoonlightWeb\MoonlightWeb.exe" 0 hl_post_prov_done
    FileOpen $0 "$PROGRAMFILES\MoonlightWeb\provisioning.json" w
    FileWrite $0 '{"internet_access_authorized":false}'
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
  !insertmacro HomeLookStopProcesses uninstall
  Push $0
  nsExec::Exec 'sc delete HomeLookVddService'
  Pop $0
  Pop $0
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "HomeLook"
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook"'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook EasyTier"'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="HomeLook Web Engine"'
!macroend
