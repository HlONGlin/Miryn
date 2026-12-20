Unicode true
RequestExecutionLevel admin
Name "Miryn Desktop Update 1.3.2"
OutFile "..\..\dist\windows\Miryn-v1.3.2-windows-x64-desktop-update.exe"
Icon "..\desktop\src-tauri\icons\icon.ico"
SetCompressor /SOLID lzma
AutoCloseWindow true
Page instfiles
Section
  SetRegView 64
  StrCpy $INSTDIR "$PROGRAMFILES64\Miryn"
  ReadRegStr $0 HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MirynService" "DisplayVersion"
  StrCmp $0 "1.3.1" 0 failed
  IfFileExists "$INSTDIR\Miryn.exe" 0 failed
  IfFileExists "$INSTDIR\Miryn-v1.3.1-client.bak" failed
  SetOutPath "$INSTDIR"
  File /oname=Miryn-1.3.2.new "..\..\target\release\miryn-desktop.exe"
  ClearErrors
  Rename "$INSTDIR\Miryn.exe" "$INSTDIR\Miryn-v1.3.1-client.bak"
  IfErrors cleanup
  Rename "$INSTDIR\Miryn-1.3.2.new" "$INSTDIR\Miryn.exe"
  IfErrors revert
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\MirynService" "DisplayVersion" "1.3.2"
  MessageBox MB_OK "Desktop updated. Restart Miryn to use version 1.3.2." /SD IDOK
  Goto done
revert:
  Rename "$INSTDIR\Miryn-v1.3.1-client.bak" "$INSTDIR\Miryn.exe"
cleanup:
  Delete "$INSTDIR\Miryn-1.3.2.new"
failed:
  MessageBox MB_ICONSTOP "Update failed. Check that Miryn 1.3.1 is installed and close the desktop app before retrying." /SD IDOK
  SetErrorLevel 2
  Quit
done:
SectionEnd
