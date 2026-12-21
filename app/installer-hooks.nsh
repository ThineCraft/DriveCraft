; DriveCraft installer hooks.
;
; After its files are in place, DriveCraft adds GridCraft, WordCraft, PdfCraft and
; SolidCraft (installed beside it) to "Open with" for this user and to the Start menu.
; They are offered, never made the default. All of it is per-user: no administrator.
; Tauri's own check (CheckIfAppIsRunning) only looks at drivecraft-app.exe. The four
; Craft apps sit beside it, so a running one would make the copy fail ("Error opening
; file for writing"), or be skipped by a silent update, or survive an uninstall. This
; reuses Tauri's own macro on each file, so it behaves the same: it uses the Windows
; Restart Manager, which matches the file in $INSTDIR (not just the process name);
; interactive runs ask "Click OK to kill it" (Cancel stops the setup), passive and
; silent runs close the app, and if that fails silent runs write the error and stop.
!macro DriveCraftCheckCraftAppsClosed
  !insertmacro CheckIfAppIsRunning "$INSTDIR\gridcraft.exe" "GridCraft"
  !insertmacro CheckIfAppIsRunning "$INSTDIR\wordcraft.exe" "WordCraft"
  !insertmacro CheckIfAppIsRunning "$INSTDIR\pdfcraft.exe" "PdfCraft"
  !insertmacro CheckIfAppIsRunning "$INSTDIR\solidcraft.exe" "SolidCraft"
!macroend

; Before any file is copied (an upgrade replaces the four Craft apps too).
!macro NSIS_HOOK_PREINSTALL
  !insertmacro DriveCraftCheckCraftAppsClosed
!macroend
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
  !insertmacro DriveCraftCheckCraftAppsClosed
  DetailPrint "Giving back the Sync button and File Explorer..."
  ExecWait '"$INSTDIR\drivecraft-app.exe" --uninstall-cleanup'
  Delete "$SMPROGRAMS\GridCraft.lnk"
  Delete "$SMPROGRAMS\WordCraft.lnk"
  Delete "$SMPROGRAMS\PdfCraft.lnk"
  Delete "$SMPROGRAMS\SolidCraft.lnk"
!macroend