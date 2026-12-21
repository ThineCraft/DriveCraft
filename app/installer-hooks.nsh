; DriveCraft installer hooks.
;
; After its files are in place, DriveCraft adds GridCraft, WordCraft, PdfCraft and
; SolidCraft (installed beside it) to "Open with" for this user and to the Start menu.
; They are offered, never made the default. All of it is per-user: no administrator.
!macro NSIS_HOOK_POSTINSTALL
  DetailPrint "Adding the Craft apps to Open with and the Start menu..."
  ExecWait '"$INSTDIR\drivecraft-app.exe" --register-apps'
  CreateShortcut "$SMPROGRAMS\GridCraft.lnk" "$INSTDIR\gridcraft.exe"
  CreateShortcut "$SMPROGRAMS\WordCraft.lnk" "$INSTDIR\wordcraft.exe"
  CreateShortcut "$SMPROGRAMS\PdfCraft.lnk" "$INSTDIR\pdfcraft.exe"
  CreateShortcut "$SMPROGRAMS\SolidCraft.lnk" "$INSTDIR\solidcraft.exe"
!macroend

; Before its files are removed, DriveCraft is asked to put back what it changed on
; this computer outside its own folders: the browser's Sync button, the folders it
; listed in File Explorer and their right-click menu, starting with Windows, and the
; Craft apps in "Open with". The user's files, the catalog, the sign-in and the logs
; are left alone.
!macro NSIS_HOOK_PREUNINSTALL
  DetailPrint "Giving back the Sync button and File Explorer..."
  ExecWait '"$INSTDIR\drivecraft-app.exe" --uninstall-cleanup'
  Delete "$SMPROGRAMS\GridCraft.lnk"
  Delete "$SMPROGRAMS\WordCraft.lnk"
  Delete "$SMPROGRAMS\PdfCraft.lnk"
  Delete "$SMPROGRAMS\SolidCraft.lnk"
!macroend