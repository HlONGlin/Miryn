Unicode true
RequestExecutionLevel admin
Name "Miryn 1.3.2"
OutFile "..\..\dist\windows\Miryn-v1.3.2-windows-x64-setup.exe"
Icon "..\desktop\src-tauri\icons\icon.ico"
SetCompressor /SOLID lzma
!include "LogicLib.nsh"
!include "x64.nsh"
!define ARP "Software\Microsoft\Windows\CurrentVersion\Uninstall\MirynService"
!define SAS_KEY "SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"
AutoCloseWindow true
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Function EnableSoftwareSas
  ClearErrors
  ReadRegDWORD $2 HKLM "${SAS_KEY}" "SoftwareSASGeneration"
  IfErrors writeOne
  IntOp $3 $2 & 1
  StrCmp $3 "1" done
  IntOp $2 $2 | 1
  WriteRegDWORD HKLM "${SAS_KEY}" "SoftwareSASGeneration" $2
  Goto done
writeOne:
  WriteRegDWORD HKLM "${SAS_KEY}" "SoftwareSASGeneration" 1
done:
FunctionEnd

Section
  SetRegView 64
  SetShellVarContext all
  StrCpy $INSTDIR "$PROGRAMFILES64\Miryn"
  ReadRegStr $1 HKLM "${ARP}" "DisplayVersion"
  StrCmp $1 "1.3.0" upgrade
  StrCmp $1 "1.3.1" upgrade
  StrCmp $1 "1.3.2" upgrade
  IfFileExists "$INSTDIR\." occupied
  ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Services\MirynService" "ImagePath"
  StrCmp $0 "" fresh occupied
occupied:
  MessageBox MB_ICONSTOP "Miryn is already installed. Please uninstall the existing service first." /SD IDOK
  SetErrorLevel 2
  Quit
upgrade:
  ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Services\MirynService" "ImagePath"
  StrCmp $0 '"$INSTDIR\MirynService.exe"' 0 occupied
  IfFileExists "$INSTDIR\Miryn.exe" +3 0
  IfFileExists "$INSTDIR\Miryn-prev.bak" 0 occupied
  Rename "$INSTDIR\Miryn-prev.bak" "$INSTDIR\Miryn.exe"
  IfFileExists "$INSTDIR\MirynService.exe" +3 0
  IfFileExists "$INSTDIR\MirynService-prev.bak" 0 occupied
  Rename "$INSTDIR\MirynService-prev.bak" "$INSTDIR\MirynService.exe"
  SetOutPath "$INSTDIR"
  File /oname=Miryn.new "..\..\target\release\miryn-desktop.exe"
  File /oname=MirynService.new "..\..\target\release\miryn-service.exe"
  Delete "$INSTDIR\Miryn-prev.bak"
  Delete "$INSTDIR\MirynService-prev.bak"
  ClearErrors
  Rename "$INSTDIR\Miryn.exe" "$INSTDIR\Miryn-prev.bak"
  IfErrors busy
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop MirynService'
  Pop $0
  Sleep 2000
  ClearErrors
  Rename "$INSTDIR\MirynService.exe" "$INSTDIR\MirynService-prev.bak"
  IfErrors restoreDesktop
  Rename "$INSTDIR\Miryn.new" "$INSTDIR\Miryn.exe"
  IfErrors restoreService
  Rename "$INSTDIR\MirynService.new" "$INSTDIR\MirynService.exe"
  IfErrors restoreBoth
  nsExec::ExecToLog '"$SYSDIR\sc.exe" config MirynService obj= LocalSystem start= auto'
  Pop $0
  nsExec::ExecToLog '"$SYSDIR\sc.exe" description MirynService "Miryn unattended remote host service (supports Windows login screen and UAC control via Miryn relay)."'
  Pop $0
  Call EnableSoftwareSas
  nsExec::ExecToLog '"$SYSDIR\sc.exe" start MirynService'
  Pop $0
  StrCmp $0 0 installed
  Delete "$INSTDIR\MirynService.exe"
restoreBoth:
  Delete "$INSTDIR\Miryn.exe"
restoreService:
  Rename "$INSTDIR\MirynService-prev.bak" "$INSTDIR\MirynService.exe"
restoreDesktop:
  Rename "$INSTDIR\Miryn-prev.bak" "$INSTDIR\Miryn.exe"
  nsExec::ExecToLog '"$SYSDIR\sc.exe" start MirynService'
  Pop $0
busy:
  Delete "$INSTDIR\Miryn.new"
  Delete "$INSTDIR\MirynService.new"
  MessageBox MB_ICONSTOP "Update failed. Exit Miryn from the tray and retry." /SD IDOK
  SetErrorLevel 4
  Quit
fresh:
  SetOutPath "$INSTDIR"
  File /oname=Miryn.exe "..\..\target\release\miryn-desktop.exe"
  File /oname=MirynService.exe "..\..\target\release\miryn-service.exe"
  nsExec::ExecToLog '"$SYSDIR\sc.exe" create MirynService binPath= "\"$INSTDIR\MirynService.exe\"" start= auto obj= LocalSystem DisplayName= "Miryn Service"'
  Pop $0
  StrCmp $0 0 created failed
created:
  nsExec::ExecToLog '"$SYSDIR\sc.exe" description MirynService "Miryn unattended remote host service (supports Windows login screen and UAC control via Miryn relay)."'
  Pop $0
  nsExec::ExecToLog '"$SYSDIR\sc.exe" failure MirynService reset= 86400 actions= restart/5000/restart/15000/restart/30000'
  Pop $0
  StrCmp $0 0 +2
  Goto rollback
  Call EnableSoftwareSas
  nsExec::ExecToLog '"$SYSDIR\sc.exe" start MirynService'
  Pop $0
  StrCmp $0 0 installed
rollback:
  nsExec::ExecToLog '"$SYSDIR\sc.exe" delete MirynService'
  Pop $0
failed:
  Delete "$INSTDIR\MirynService.exe"
  Delete "$INSTDIR\Miryn.exe"
  RMDir "$INSTDIR"
  SetErrorLevel 3
  Quit
installed:
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortcut "$SMPROGRAMS\Miryn.lnk" "$INSTDIR\Miryn.exe"
  WriteRegStr HKLM "${ARP}" "DisplayName" "Miryn Desktop and Service"
  WriteRegStr HKLM "${ARP}" "DisplayVersion" "1.3.2"
  WriteRegStr HKLM "${ARP}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "${ARP}" "DisplayIcon" "$INSTDIR\Miryn.exe"
SectionEnd

Section "Uninstall"
  SetRegView 64
  SetShellVarContext all
  StrCpy $INSTDIR "$PROGRAMFILES64\Miryn"
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Miryn"
  StrCmp $0 '"$INSTDIR\Miryn.exe" --autostart' 0 +2
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Miryn"
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop MirynService'
  Pop $0
  Sleep 1500
  nsExec::ExecToLog '"$SYSDIR\sc.exe" delete MirynService'
  Pop $0
  DeleteRegKey HKLM "${ARP}"
  Delete "$SMPROGRAMS\Miryn.lnk"
  Delete /REBOOTOK "$INSTDIR\Miryn.exe"
  Delete /REBOOTOK "$INSTDIR\MirynService.exe"
  Delete /REBOOTOK "$INSTDIR\Miryn-1.3.0.bak"
  Delete /REBOOTOK "$INSTDIR\MirynService-1.3.0.bak"
  Delete /REBOOTOK "$INSTDIR\Miryn-prev.bak"
  Delete /REBOOTOK "$INSTDIR\MirynService-prev.bak"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir /REBOOTOK "$INSTDIR"
SectionEnd
