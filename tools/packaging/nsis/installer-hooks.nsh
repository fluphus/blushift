; Blushift NSIS installer hooks (R50 fix, review report Minor 9).
;
; Wired from app/src-tauri/tauri.conf.json:
;   bundle.windows.nsis.installerHooks = "../../tools/packaging/nsis/installer-hooks.nsh"
; (path is relative to app/src-tauri/tauri.conf.json).
;
; Background (per-user install layout, installMode=currentUser):
;   $INSTDIR            = %LOCALAPPDATA%\Blushift
;   WebView2 data dir   = %LOCALAPPDATA%\com.blushift.app (bundle identifier)
;   app-created data    = %LOCALAPPDATA%\Blushift\{deps,data,logs}
;
; Tauri's "delete app data" uninstall checkbox only removes
; $APPDATA\$BUNDLEID and $LOCALAPPDATA\$BUNDLEID (com.blushift.app); it does NOT
; remove the app-created data under %LOCALAPPDATA%\Blushift (deps downloaded by the
; dependency wizard, KEYDB private copy, helper logs, libmmbd64.dll deployed into the
; portable mpv directory, ...).
;
; This hook extends that cleanup to the app-created data directories, and only runs
; when the user explicitly checked "delete app data" ($DeleteAppDataCheckboxState = 1)
; and this is not an update ($UpdateMode <> 1). The default "uninstall keeps user data"
; semantics is unchanged (see docs/PACKAGING.md section 5 / 9).
;
; NOTE: $DeleteAppDataCheckboxState / $UpdateMode are declared globally by the Tauri
; generated installer.nsi; this POSTUNINSTALL hook is inserted at the end of the
; uninstall section, after the template's own app-data deletion block.

; The desktop and CLI must both work standalone. Their copies of the embedded
; disc guide and WebUI are about 40 MiB apart in Tauri's solid stream. A 48 MiB
; dictionary lets LZMA reuse that data without changing either executable.
SetCompressorDictSize 48

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
  ${AndIf} $DeleteAppDataCheckboxState = 1
    ; App-created data: deps deployed by the wizard, KEYDB private copy, logs
    ; (libmmbd64.dll is copied by the app into deps\mpv\<version>\ and removed with deps).
    RmDir /r "$LOCALAPPDATA\${PRODUCTNAME}\deps"
    RmDir /r "$LOCALAPPDATA\${PRODUCTNAME}\data"
    RmDir /r "$LOCALAPPDATA\${PRODUCTNAME}\logs"
    ; Only remove the root when empty (never touch unrelated user files).
    RMDir "$LOCALAPPDATA\${PRODUCTNAME}"
  ${EndIf}
!macroend
