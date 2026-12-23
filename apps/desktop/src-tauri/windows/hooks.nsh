!include LogicLib.nsh

; Tauri's "Delete the application data" box only clears %APPDATA% and %LOCALAPPDATA%, but Verre
; keeps its data in VERRE_HOME or %USERPROFILE%\.verre. A folder is cleared only when everything
; in it is something Verre creates, and subfolders go through cmd's rmdir because NSIS's RMDir /r
; follows junctions out of the folder. Quick chat folders hold the user's own work, so the default
; quick chat folder is removed only when it is empty.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    Call un.DeleteVerreData
  ${EndIf}
!macroend

Function un.DeleteVerreData
  Push $0
  Push $1
  Push $2
  ReadEnvStr $0 VERRE_HOME
  Push $0
  Call un.DeleteVerreDataIn
  ReadRegStr $1 HKCU "Environment" "VERRE_HOME"
  ExpandEnvStrings $1 $1
  ${If} $1 != $0
    Push $1
    Call un.DeleteVerreDataIn
  ${EndIf}
  ReadEnvStr $2 USERPROFILE
  ${If} $2 == ""
    StrCpy $2 $PROFILE
  ${EndIf}
  StrCpy $2 "$2\.verre"
  ${If} $2 != $0
  ${AndIf} $2 != $1
    Push $2
    Call un.DeleteVerreDataIn
  ${EndIf}
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

Function un.DeleteVerreDataIn
  Exch $0
  Push $1
  Push $2
  Push $3
  Push $4

  StrCpy $1 ""
  StrCpy $2 0
  ${Do}
    StrCpy $3 $0 1 $2
    ${If} $3 == ""
      ${ExitDo}
    ${EndIf}
    ${If} $3 == "/"
      StrCpy $3 "\"
    ${EndIf}
    StrCpy $1 "$1$3"
    IntOp $2 $2 + 1
  ${Loop}
  StrCpy $0 $1
  ${Do}
    StrCpy $1 $0 1 -1
    ${If} $1 != "\"
      ${ExitDo}
    ${EndIf}
    StrCpy $0 $0 -1
  ${Loop}
  StrCpy $1 $0 2 1
  StrCpy $2 $0 2
  ${If} $1 != ":\"
  ${AndIf} $2 != "\\"
    Goto done
  ${EndIf}
  IfFileExists "$0\core.lock" 0 done

  StrCpy $4 1
  FindFirst $1 $2 "$0\*"
  ${DoWhile} $2 != ""
    ${If} $2 != "."
    ${AndIf} $2 != ".."
      Push $2
      Call un.IsVerreDataEntry
      Pop $3
      ${If} $3 = 0
        StrCpy $4 0
      ${EndIf}
    ${EndIf}
    FindNext $1 $2
  ${Loop}
  FindClose $1
  ${If} $4 = 0
    ${If} $LANGUAGE = 2052
      StrCpy $3 "Verre 的数据文件夹里还有不是 Verre 创建的文件，所以保留了它："
    ${ElseIf} $LANGUAGE = 1028
      StrCpy $3 "Verre 的資料夾裡還有不是 Verre 建立的檔案，所以保留了它："
    ${ElseIf} $LANGUAGE = 1041
      StrCpy $3 "Verre が作成していないファイルも入っているため、Verre のデータフォルダーは残しました："
    ${ElseIf} $LANGUAGE = 1042
      StrCpy $3 "Verre가 만들지 않은 파일도 있어서 Verre 데이터 폴더를 남겨 두었습니다:"
    ${ElseIf} $LANGUAGE = 1034
      StrCpy $3 "Se conservó la carpeta de datos de Verre porque también contiene archivos que Verre no creó:"
    ${ElseIf} $LANGUAGE = 1031
      StrCpy $3 "Der Datenordner von Verre wurde behalten, weil er auch Dateien enthält, die Verre nicht erstellt hat:"
    ${ElseIf} $LANGUAGE = 1036
      StrCpy $3 "Le dossier de données de Verre a été conservé, car il contient aussi des fichiers que Verre n’a pas créés :"
    ${Else}
      StrCpy $3 "Verre's data folder was kept because it also holds files Verre did not create:"
    ${EndIf}
    MessageBox MB_OK|MB_ICONINFORMATION "$3$\r$\n$0" /SD IDOK
    Goto done
  ${EndIf}

  FindFirst $1 $2 "$0\*"
  ${DoWhile} $2 != ""
    ${If} $2 != "."
    ${AndIf} $2 != ".."
      Push $2
      Call un.IsVerreDataEntry
      Pop $3
      ${If} $3 = 1
        ${If} ${FileExists} "$0\$2\*.*"
          nsExec::Exec '"$SYSDIR\cmd.exe" /c rmdir /s /q "$0\$2"'
          Pop $3
        ${Else}
          Delete "$0\$2"
        ${EndIf}
        RMDir "$0\$2"
      ${ElseIf} $3 = 2
        RMDir "$0\$2"
      ${EndIf}
    ${EndIf}
    FindNext $1 $2
  ${Loop}
  FindClose $1

  ${If} ${FileExists} "$0\scratch\*.*"
    ${If} $LANGUAGE = 2052
      StrCpy $3 "快速对话里的文件属于你自己，已保留在："
    ${ElseIf} $LANGUAGE = 1028
      StrCpy $3 "快速對話裡的檔案屬於你自己，已保留在："
    ${ElseIf} $LANGUAGE = 1041
      StrCpy $3 "クイックチャットのファイルはあなたのものなので、次の場所に残しました："
    ${ElseIf} $LANGUAGE = 1042
      StrCpy $3 "빠른 대화의 파일은 사용자의 것이므로 다음 위치에 남겨 두었습니다:"
    ${ElseIf} $LANGUAGE = 1034
      StrCpy $3 "Los archivos de los chats rápidos son tuyos y se conservaron en:"
    ${ElseIf} $LANGUAGE = 1031
      StrCpy $3 "Die Dateien der Schnellchats gehören dir und wurden hier behalten:"
    ${ElseIf} $LANGUAGE = 1036
      StrCpy $3 "Les fichiers des discussions rapides vous appartiennent et ont été conservés ici :"
    ${Else}
      StrCpy $3 "Your quick chat files are your own work and were kept in:"
    ${EndIf}
    MessageBox MB_OK|MB_ICONINFORMATION "$3$\r$\n$0\scratch" /SD IDOK
  ${EndIf}

  StrCpy $4 0
  FindFirst $1 $2 "$0\*"
  ${DoWhile} $2 != ""
    ${If} $2 != "."
    ${AndIf} $2 != ".."
      StrCpy $4 1
    ${EndIf}
    FindNext $1 $2
  ${Loop}
  FindClose $1
  ${If} $4 = 0
    RMDir "$0"
  ${EndIf}

  done:
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

Function un.IsVerreDataEntry
  Exch $0
  Push $1
  Push $2
  StrCpy $2 0
  ${If} $0 == "core.lock"
  ${OrIf} $0 == "config.json"
  ${OrIf} $0 == "state.json"
  ${OrIf} $0 == "desktop-recovery.json"
  ${OrIf} $0 == "index.db"
  ${OrIf} $0 == "index.db-wal"
  ${OrIf} $0 == "index.db-shm"
  ${OrIf} $0 == "index.db-journal"
  ${OrIf} $0 == "rate-limits.json"
  ${OrIf} $0 == "logs"
  ${OrIf} $0 == "raw"
  ${OrIf} $0 == "side"
  ${OrIf} $0 == "attachments"
  ${OrIf} $0 == "voice"
  ${OrIf} $0 == "webview"
  ${OrIf} $0 == "webview-instances"
    StrCpy $2 1
  ${EndIf}
  ${If} $0 == "scratch"
    StrCpy $2 2
  ${EndIf}
  StrCpy $1 $0 4
  ${If} $1 == ".tmp"
    StrLen $1 $0
    ${If} $1 = 10
      StrCpy $2 1
    ${EndIf}
  ${EndIf}
  StrCpy $0 $2
  Pop $2
  Pop $1
  Exch $0
FunctionEnd
