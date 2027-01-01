; "Send to > Legion" in the menu of every file. The app offers the files it is started with to a
; machine.
!macro NSIS_HOOK_POSTINSTALL
  CreateShortcut "$SENDTO\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$SENDTO\${PRODUCTNAME}.lnk"
!macroend
