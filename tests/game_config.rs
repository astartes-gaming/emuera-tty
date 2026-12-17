//! The game's Emuera settings (CSV/_default.config, emuera.config,
//! CSV/_fixed.config) change how scripts are read and run, as in Emuera.
//! One small game per setting, with and without it.
mod common;
use common::{game, run, temp_dir};

/// Emuera's messages in Japanese whatever the system's language: the
/// tests compare Emuera's own words.
const JAPANESE_MESSAGES: &str = "Emueraの表示言語:日本語\n";

/// Run `erb` (an `@SYSTEM_TITLE` that prints and QUITs) with `config` as
/// the game's emuera.config and `files` beside it; the output.
fn play(tag: &str, config: &str, files: &[(&str, &str)], erb: &str) -> String {
    let dir = temp_dir(tag);
    let config = format!("{}{}", JAPANESE_MESSAGES, config);
    let mut all = vec![("emuera.config", config.as_str()), ("ERB/T.ERB", erb)];
    all.extend_from_slice(files);
    game(&dir, &all);
    let out = run(&dir, b"", None);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// `_Rename.csvを利用する` (off unless set) and `_Replace.csvを利用する`
/// (on unless set): Emuera reads each file only when its setting is on
/// (Process.Initialize).
#[test]
fn rename_and_replace_files_follow_the_settings() {
    let files = [("CSV/_Rename.csv", "ほげ,[[HOGE]]\n"), ("CSV/_Replace.csv", "お金の単位,G\n")];
    let erb = "@SYSTEM_TITLE\nPRINTFORML [[HOGE]] %MONEYSTR(5)%\nQUIT\n";
    let on = play("cfg-rename-on", "_Rename.csvを利用する:YES\n", &files, erb);
    assert!(on.contains("ほげ 5G") || on.contains("ほげ G5"), "{on}");
    // unset: no _Rename.csv (Emuera's default), _Replace.csv used
    let unset = play("cfg-rename-unset", "", &files, erb);
    assert!(unset.contains("[[HOGE]] 5G") || unset.contains("[[HOGE]] G5"), "{unset}");
    let off = play("cfg-replace-off", "USE _REPLACE.CSV FILE:NO\n", &files, erb);
    assert!(off.contains("[[HOGE]] $5"), "Emuera's own currency sign: {off}");
    // on, without the file: Emuera's message
    let missing = play("cfg-rename-missing", "_Rename.csvを利用する:YES\n", &[], "@SYSTEM_TITLE\nQUIT\n");
    assert!(missing.contains("_Rename.csvが見つかりません"), "{missing}");
}

/// ロード時にレポートを表示する: Emuera prints each file as it loads it, in
/// its load order (CSV tables by Emuera's names, Chara*.csv, ERH, then ERB
/// files by their path under ERB), then its two script passes and, after
/// the warnings, ロード完了. Off (the default): none of it.
#[test]
fn loading_report_follows_the_setting() {
    let files = [
        ("CSV/_Rename.csv", "ほげ,[[HOGE]]\n"),
        ("CSV/Abl.csv", "0,技巧\n"),
        ("CSV/Talent.csv", "0,処女\n"),
        ("CSV/Chara0.csv", "番号,0\n名前,あなた\n"),
        ("ERB/DEFS.ERH", "#DIM GLOBALX\n"),
        ("ERB/SUB/B.ERB", "@B\nRETURN\n"),
    ];
    let erb = "@SYSTEM_TITLE\nPRINTL title\nQUIT\n";
    let on = play("cfg-report-on", "ロード時にレポートを表示する:YES\n_Rename.csvを利用する:YES\nサブディレクトリを検索する:YES\n", &files, erb);
    let want = [
        "_Rename.csv読み込み中・・・",
        "ABL.CSV読み込み中・・・",
        "TALENT.CSV読み込み中・・・",
        "Chara0.csv読み込み中・・・",
        "DEFS.ERH読み込み中・・・",
        "T.ERB読み込み中・・・",
        "SUB/B.ERB読み込み中・・・",
        "ユーザー定義関数のリストを構築中・・・",
        "スクリプトの構文チェック中・・・",
        "ロード完了",
        "title",
    ];
    let mut at = 0;
    for w in want {
        let found = on[at..].find(w).unwrap_or_else(|| panic!("{w} missing or out of order:\n{on}"));
        at += found + w.len();
    }
    let off = play("cfg-report-off", "_Rename.csvを利用する:YES\n", &files, erb);
    assert!(!off.contains("読み込み中") && !off.contains("ロード完了") && off.contains("title"), "{off}");
}

/// 全角スペースをホワイトスペースに含める (on unless set): off, a full-width
/// space where Emuera lexes code is an error, and allowed in text: string
/// literals, FORM text, `\@ ? # \@` branches, PRINT's raw text.
#[test]
fn full_width_space_follows_the_setting() {
    let off = "全角スペースをホワイトスペースに含める:NO\n";
    let ok = "@SYSTEM_TITLE\n#DIMS SS\nSS = text　with a space\nPRINTL raw　text\nPRINTFORML %\"a　b\"% %\\@ 1 ? x # 　 \\@% %SS%\nPRINTFORML {1 + 1}\nQUIT\n";
    let out = play("cfg-space-text", off, &[], ok);
    assert!(out.contains("raw　text") && out.contains("a　b x text　with a space") && out.contains('2'), "{out}");
    let after_name = play("cfg-space-cmd", off, &[], "@SYSTEM_TITLE\nPRINTL　x\nQUIT\n");
    assert!(after_name.contains("命令の直後に半角スペース・タブ以外の文字が来ています"), "{after_name}");
    let in_expr = play("cfg-space-expr", off, &[], "@SYSTEM_TITLE\nPRINTFORML {1　+ 1}\nQUIT\n");
    assert!(in_expr.contains("予期しない全角スペースを発見しました"), "{in_expr}");
    let lhs = play("cfg-space-lhs", off, &[], "@SYSTEM_TITLE\nLOCAL　= 1\nQUIT\n");
    assert!(lhs.contains("予期しない全角スペースを発見しました"), "{lhs}");
    // on (Emuera's default): whitespace
    let on = play("cfg-space-on", "", &[], "@SYSTEM_TITLE\nPRINTFORML {1　+ 1}\nLOCAL　= 3\nPRINTFORML {LOCAL}\nQUIT\n");
    assert!(on.contains('2') && on.contains('3') && !on.contains("全角"), "{on}");
}

/// FORM中の三連記号を展開しない (off unless set): `***` is NAME:TARGET,
/// `+++` CALLNAME:MASTER (Emuera's StrForm).
#[test]
fn triple_symbols_follow_the_setting() {
    let erb = "@SYSTEM_TITLE\nADDVOIDCHARA\nNAME:0 = Reimu\nCALLNAME:0 = Rei\nTARGET = 0\nMASTER = 0\nPRINTFORML [***][+++][**]\nQUIT\n";
    let expand = play("cfg-triple-on", "", &[], erb);
    assert!(expand.contains("[Reimu][Rei][**]"), "{expand}");
    let keep = play("cfg-triple-off", "FORM中の三連記号を展開しない:YES\n", &[], erb);
    assert!(keep.contains("[***][+++][**]"), "{keep}");
}

/// 行連結の改行コードの置換文字列: what joins the lines of a `{ … }` block.
#[test]
fn continuation_joins_with_the_setting() {
    let erb = "@SYSTEM_TITLE\n{\nPRINTFORML a\nb\n}\nQUIT\n";
    assert!(play("cfg-cont-default", "", &[], erb).contains("a b"));
    let dash = play("cfg-cont-dash", "行連結の改行コードの置換文字列:\"-\"\n", &[], erb);
    assert!(dash.contains("a-b"), "{dash}");
}

/// ユーザー関数の引数に自動的にTOSTRを補完する (off unless set): an integer
/// passed to a string parameter is Emuera's error, or TOSTR'd when on; a
/// string to an integer parameter is always an error
/// (Process.CalledFunction.cs, UserDefinedFunctionArgument).
#[test]
fn user_function_arguments_follow_the_settings() {
    let erb = "@SYSTEM_TITLE\nCALL F, 5\nQUIT\n@F, ARGS\nPRINTFORML [%ARGS%]\n";
    let off = play("cfg-tostr-off", "", &[], erb);
    assert!(off.contains("\"@F\"の1番目の引数を整数型から文字列型に変換できません") && !off.contains("[5]"), "{off}");
    let on = play("cfg-tostr-on", "ユーザー関数の引数に自動的にTOSTRを補完する:YES\n", &[], erb);
    assert!(on.contains("[5]"), "{on}");
    let str_to_int = play("cfg-tostr-str", "ユーザー関数の引数に自動的にTOSTRを補完する:YES\n", &[], "@SYSTEM_TITLE\nCALL G, \"x\"\nQUIT\n@G, ARG\n");
    assert!(str_to_int.contains("\"@G\"の1番目の引数を文字列型から整数型に変換できません"), "{str_to_int}");
    // ユーザー関数の全ての引数の省略を許可する: ARG/ARGS/private parameters
    // default to 0 / ""; another variable has no default
    let omit = "@SYSTEM_TITLE\nCALL H\nCALL K\nQUIT\n@H, ARG, ARGS\nPRINTFORML h[{ARG}][%ARGS%]\n@K, FLAG:3\nPRINTFORML k[{FLAG:3}]\n";
    let strict = play("cfg-omit-off", "", &[], omit);
    assert!(strict.contains("h[0][]") && strict.contains("\"@K\"の1番目の引数は省略できません") && !strict.contains("k["), "{strict}");
    let lax = play("cfg-omit-on", "ユーザー関数の全ての引数の省略を許可する:YES\n", &[], omit);
    assert!(lax.contains("k[0]"), "{lax}");
}

/// キャラクタ変数の引数を補完しない (off unless set): on, `CFLAG:3` (one
/// index of two) is Emuera's error instead of `CFLAG:TARGET:3`.
#[test]
fn character_variables_follow_the_no_target_setting() {
    let erb = "@SYSTEM_TITLE\nADDVOIDCHARA\nADDVOIDCHARA\nTARGET = 1\nCFLAG:1:3 = 7\nPRINTFORML [{CFLAG:1:3}][{CFLAG:3}]\nQUIT\n";
    let filled = play("cfg-notarget-off", "", &[], erb);
    assert!(filled.contains("[7][7]"), "{filled}");
    let strict = play("cfg-notarget-on", "キャラクタ変数の引数を補完しない:YES\n", &[], erb);
    assert!(strict.contains("キャラクタ配列変数\"CFLAG\"の引数は省略できません") && !strict.contains("[7]"), "{strict}");
}

/// 文字列変数の代入に文字列式を強制する (off unless set): on, `STR = text`
/// is Emuera's error and `STR '= "text"` the way to assign.
#[test]
fn string_assignment_follows_the_setting() {
    let erb = "@SYSTEM_TITLE\nRESULTS '= \"a\"\nPRINTFORML [%RESULTS%]\nRESULTS = b\nPRINTFORML [%RESULTS%]\nQUIT\n";
    assert!(play("cfg-strset-off", "", &[], erb).contains("[b]"));
    let strict = play("cfg-strset-on", "文字列変数の代入に文字列式を強制する:YES\n", &[], erb);
    assert!(strict.contains("[a]") && strict.contains("文字列代入は禁止されています") && !strict.contains("[b]"), "{strict}");
}

/// 擬似変数RANDの仕様をeramakerに合わせる (off unless set): RAND:0 is an
/// error; on, 0 gives 0 and a negative argument counts as positive.
#[test]
fn rand_follows_the_setting() {
    let erb = "@SYSTEM_TITLE\nLOCAL = 0\nPRINTFORML [{RAND:(LOCAL - 3) < 3}]\nPRINTFORML [{RAND:LOCAL}]\nQUIT\n";
    let strict = play("cfg-rand-off", "", &[], erb);
    assert!(strict.contains("RANDの引数に0以下の値(-3)が指定されました"), "{strict}");
    let compat = play("cfg-rand-on", "擬似変数RANDの仕様をeramakerに合わせる:YES\n", &[], erb);
    assert!(compat.contains("[1]\n") && compat.contains("[0]"), "{compat}");
}

/// TIMESの計算をeramakerにあわせる (off unless set): off, the factor is a
/// .NET decimal, so 100 TIMES 0.29 is 29; on, doubles make it 28.
#[test]
fn times_follows_the_setting() {
    let erb = "@SYSTEM_TITLE\nLOCAL = 100\nTIMES LOCAL, 0.29\nPRINTFORML [{LOCAL}]\nQUIT\n";
    assert!(play("cfg-times-off", "", &[], erb).contains("[29]"));
    let eramaker = play("cfg-times-on", "TIMESの計算をeramakerにあわせる:YES\n", &[], erb);
    assert!(eramaker.contains("[28]"), "{eramaker}");
}

/// CALLNAMEが空文字列の時にNAMEを代入する (off unless set): a character
/// without 呼び名 has an empty CALLNAME, or its NAME when on.
#[test]
fn callname_follows_the_setting() {
    let files = [("CSV/Chara1.csv", "番号,1\n名前,Reimu\n")];
    let erb = "@SYSTEM_TITLE\nADDCHARA 1\nPRINTFORML [%CALLNAME:0%]\nQUIT\n";
    assert!(play("cfg-callname-off", "", &files, erb).contains("[]"));
    let on = play("cfg-callname-on", "CALLNAMEが空文字列の時にNAMEを代入する:YES\n", &files, erb);
    assert!(on.contains("[Reimu]"), "{on}");
}

/// イベント関数のCALLを許可する (off unless set): CALL can't reach an event
/// function; on, it runs the first definition only.
#[test]
fn calling_event_functions_follows_the_setting() {
    let erb = "@SYSTEM_TITLE\nTRYCALL EVENTEND\nPRINTL after\nCALL EVENTEND\nQUIT\n@EVENTEND\nPRINTL one\n@EVENTEND\nPRINTL two\n";
    let off = play("cfg-callevent-off", "", &[], erb);
    assert!(off.contains("after") && off.contains("@EVENTEND not found") && !off.contains("one"), "{off}");
    let on = play("cfg-callevent-on", "イベント関数のCALLを許可する:YES\n", &[], erb);
    assert!(on.matches("one").count() == 2 && !on.contains("two"), "{on}");
}

/// SPキャラを使用する (off unless set): off, ADDSPCHARA, GETSPCHARA and an
/// SP argument to the CSV functions are Emuera's error; on, a character
/// whose CFLAG:0 isn't 0 is SP, found by GETSPCHARA, not by GETCHARA.
#[test]
fn sp_characters_follow_the_setting() {
    let files = [("CSV/Chara1.csv", "番号,1\n名前,Reimu\n")];
    let erb = "@SYSTEM_TITLE\nADDCHARA 1\nADDCHARA 1\nCFLAG:0:0 = 1\nPRINTFORML [{GETCHARA(1)}][{GETCHARA(1, 1)}][%CSVNAME(1)%]\nPRINTFORML [{GETSPCHARA(1)}]\nADDSPCHARA 1\nPRINTFORML [{CHARANUM}]\nQUIT\n";
    let off = play("cfg-sp-off", "", &files, erb);
    assert!(off.contains("[0][0][Reimu]") && off.contains("SPキャラ関係の機能は標準では使用できません"), "{off}");
    let on = play("cfg-sp-on", "SPキャラを使用する:YES\n", &files, erb);
    assert!(on.contains("[1][1][Reimu]") && on.contains("[0]") && on.contains("[3]"), "{on}");
}

/// VARSIZE(name[, dimension]): the dimension from the left, 0 when left
/// out; from 1 with VARSIZEの次元指定をERD機能に合わせる.
#[test]
fn varsize_follows_the_setting() {
    let erb = "@SYSTEM_TITLE\n#DIM HOGE, 1, 2, 3\nPRINTFORML [{VARSIZE(\"HOGE\")}][{VARSIZE(\"HOGE\", 1)}][{VARSIZE(\"HOGE\", 2)}]\nPRINTFORML [{VARSIZE(\"HOGE\", 3)}]\nQUIT\n";
    let zero = play("cfg-varsize-off", "", &[], erb);
    assert!(zero.contains("[1][2][3]") && zero.contains("存在しない次元の長さを取得しようとしました"), "{zero}");
    let erd = play("cfg-varsize-on", "VARSIZEの次元指定をERD機能に合わせる:YES\n", &[], erb);
    assert!(erd.contains("[1][1][2]") && erd.contains("[3]"), "{erd}");
}

/// ERD機能を利用する (on unless set): off, `RFLAG.csv` and `*.ERD` files give
/// no index names.
#[test]
fn erd_files_follow_the_setting() {
    let files = [("CSV/RFLAG.csv", "3,さん\n"), ("ERB/T.ERH", "#DIM SAVEDATA RFLAG, 10\n")];
    let erb = "@SYSTEM_TITLE\nRFLAG:さん = 5\nPRINTFORML [{RFLAG:3}]\nQUIT\n";
    assert!(play("cfg-erd-on", "", &files, erb).contains("[5]"));
    let off = play("cfg-erd-off", "ERD機能を利用する:NO\n", &files, erb);
    assert!(!off.contains("[5]"), "{off}");
}

/// 内部で使用する東アジア言語: STRLENS counts bytes in that code page, then
/// Shift_JIS (Emuera's LangManager.GetByteCountLang): Hangul is 2 bytes in
/// Korean's 949 and 1 (`?`) in Japanese's 932.
#[test]
fn byte_lengths_follow_the_language_setting() {
    let erb = "@SYSTEM_TITLE\nPRINTFORML [{STRLENS(\"한글\")}][{STRLENS(\"あa\")}]\nQUIT\n";
    assert!(play("cfg-lang-jp", "", &[], erb).contains("[2][3]"));
    let kr = play("cfg-lang-kr", "内部で使用する東アジア言語:KOREAN\n", &[], erb);
    assert!(kr.contains("[4][3]"), "{kr}");
}

/// An index outside an array is Emuera's error, read or write, 1-D arrays
/// included (emuera-tty used to grow them).
#[test]
fn indices_out_of_range_are_errors() {
    let write = play("oor-write", "", &[], "@SYSTEM_TITLE\nFLAG:10000 = 1\nPRINTL after\nQUIT\n");
    assert!(write.contains("配列変数\"FLAG\"の第1引数(10000)は配列の範囲外です") && !write.contains("after"), "{write}");
    let read = play("oor-read", "", &[], "@SYSTEM_TITLE\n#DIM ARR, 3\nPRINTFORML {ARR:3}\nQUIT\n");
    assert!(read.contains("配列変数\"ARR\"の第1引数(3)は配列の範囲外です"), "{read}");
    let chara = play("oor-chara", "", &[], "@SYSTEM_TITLE\nADDVOIDCHARA\nPRINTFORML {CFLAG:0:-1}\nQUIT\n");
    assert!(chara.contains("キャラクタ配列変数\"CFLAG\"の第2引数(-1)はキャラ登録番号または配列の範囲外です"), "{chara}");
    let last = play("oor-last", "", &[], "@SYSTEM_TITLE\nFLAG:9999 = 4\nPRINTFORML [{FLAG:9999}]\nQUIT\n");
    assert!(last.contains("[4]"), "{last}");
}

/// `--check` reports what Emuera reports while loading, filtered by the
/// game's warning settings.
fn check(tag: &str, config: &str, erb: &str) -> String {
    let dir = temp_dir(tag);
    let config = format!("{}{}", JAPANESE_MESSAGES, config);
    game(&dir, &[("emuera.config", config.as_str()), ("ERB/T.ERB", erb)]);
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_emuera-tty")).arg(&dir).arg("--check").env("EMUERA_TTY_TESTING", "1").output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

/// A character CSV row naming something its name CSV doesn't define
/// (`CSTR,仕事情報,…` without 仕事情報 in CSTR.csv: a game whose CSTR.csv
/// was translated but not its characters): Emuera's level-1 warning, the
/// row skipped, the rest of the character loaded.
#[test]
fn load_warnings_for_chara_csv_keys() {
    let dir = temp_dir("lw-chara");
    let config = format!("{}", JAPANESE_MESSAGES);
    game(
        &dir,
        &[
            ("emuera.config", config.as_str()),
            ("CSV/CSTR.csv", "0,職業\n"),
            ("CSV/Chara1.csv", "名前,早い\n番号,1\n名前,霊夢\nCSTR,仕事情報,巫女\nCSTR,職業,巫女\nなぞ,1\n"),
            ("ERB/T.ERB", "@SYSTEM_TITLE\nADDCHARA 1\nPRINTFORML [%CSTR:0:0%] [%NAME:0%]\nQUIT\n"),
        ],
    );
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_emuera-tty")).arg(&dir).arg("--check").env("EMUERA_TTY_TESTING", "1").output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    for want in [
        "警告Lv1:Chara1.csv:1行目:番号が定義される前に他のデータが始まりました",
        "警告Lv1:Chara1.csv:4行目:\"cstr.csv\"の中に\"仕事情報\"の定義がありません",
        "警告Lv1:Chara1.csv:6行目:\"なぞ\"は解釈できない識別子です",
    ] {
        assert!(out.contains(want), "{want:?} missing:\n{out}");
    }
    // the character still loads, without the skipped row
    let ran = run(&dir, b"", None);
    assert!(ran.contains("[巫女] [霊夢]"), "{ran}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What Emuera-EE reports at load and emuera-tty's lenient compiler let
/// through: a `#` line after a statement (ignored, so its #DIMS is
/// missing), `%number%`, `{string}`, an unmatched `%`; the lines are
/// errors when run, as there.
#[test]
fn load_warnings_for_late_dims_and_form_types() {
    let erb = "@SYSTEM_TITLE\nCALL LATE\nQUIT\n@LATE\n#DIM XX\nXX = 1\n#DIMS LOC_TEXT\nLOC_TEXT '= \"here\"\n\
        @FORMS(NN)\n#DIM NN\n#DIMS SS\nPRINTFORML %NN%\nPRINTFORML 0% (100% damage)\nPRINTFORML {SS}\nPRINTFORML %SS% {NN} \\% ok\n";
    let out = check("lw-forms", "", erb);
    for want in [
        "警告Lv1:T.ERB:7行目:関数宣言の直後以外で#行が使われています",
        "警告Lv2:T.ERB:8行目:\"LOC_TEXT\"は解釈できない識別子です",
        "T.ERB:12: %%の中の式が文字列式ではありません",
        "T.ERB:13: '%'が使われましたが対応する'%'が見つかりません",
        "T.ERB:14: {{}}の中の式が数式ではありません",
    ] {
        // Accept both T.ERB (Unix) and ERB\T.ERB (Windows keeps backslashes)
        let want_alt = want.replace("T.ERB:", "ERB\\T.ERB:");
        assert!(out.contains(want) || out.contains(&want_alt), "{want:?} missing (tried {want_alt:?}):\n{out}");
    }
    // (the well-typed line and the escaped % are fine)
    assert!(!out.contains("T.ERB:15:"), "{out}");
    // running the line whose #DIMS was ignored is an error
    let run = play("lw-late-run", "", &[], "@SYSTEM_TITLE\nCALL LATE\nQUIT\n@LATE\n#DIM XX\nXX = 1\n#DIMS LOC_TEXT\nLOC_TEXT '= \"here\"\n");
    assert!(run.contains("LOC_TEXT"), "{run}");
}

/// Emuera's CheckUserPrivateVarName: a function's `#DIM` named like a
/// built-in variable (every letter A–Z is one) is refused at load with a
/// level-2 warning, and inside the function the name stays the built-in
/// variable (so its value outlives the call).
#[test]
fn private_dim_of_a_builtin_name_is_refused() {
    let erb = "@SYSTEM_TITLE\nX = 5\nCALL SETX\nPRINTFORML X={X}\nQUIT\n@SETX\n#DIM X\nX = 7\n";
    let out = check("dim-builtin", "", erb);
    // Accept both T.ERB (Unix) and ERB\T.ERB (Windows keeps backslashes)
    let want = "警告Lv2:T.ERB:7行目:変数名\"X\"はEmueraの変数名として使われています";
    assert!(out.contains(want) || out.contains(&want.replace("T.ERB:", "ERB\\T.ERB:")), "{out}");
    let run = play("dim-builtin-run", "", &[], erb);
    assert!(run.contains("X=7"), "the global X is the one set: {run}");
}

/// ADDDEFCHARA works only in @SYSTEM_TITLE itself, not in a function it
/// calls (Emuera's CanNotUseOutsideSystemtitle).
#[test]
fn adddefchara_only_in_system_title() {
    let ok = play("adddef-title", "", &[], "@SYSTEM_TITLE\nADDDEFCHARA\nPRINTFORML N={CHARANUM}\nQUIT\n");
    assert!(ok.contains("N=1"), "{ok}");
    let called = play("adddef-called", "", &[], "@SYSTEM_TITLE\nCALL MAKE\nQUIT\n@MAKE\nADDDEFCHARA\n");
    assert!(called.contains("@SYSTEM_TITLE以外でこの命令を使うことはできません"), "{called}");
}

/// A CALLFORM name is FORM text, type-checked like PRINTFORM's: a string
/// inside `{…}` is rejected (Emuera's IsNotNumericBrace), `%…%` works.
#[test]
fn callform_names_are_type_checked() {
    let erb = |name: &str| format!("@SYSTEM_TITLE\nCALLFORM {name}\nQUIT\n@X_F\nPRINTL called\n");
    assert!(play("callform-ok", "", &[], &erb("X_%\"F\"%")).contains("called"));
    let bad = play("callform-brace", "", &[], &erb("X_{\"F\"}"));
    assert!(bad.contains("{{}}の中の式が数式ではありません") && !bad.contains("called"), "{bad}");
}

/// A bare CSV name is read as one only inside a variable's index
/// (Emuera's ExpressionParser); as CVARSET's or a CSV function's argument
/// it is CanNotInterpreted.
#[test]
fn bare_csv_names_only_in_indices() {
    let files = [("CSV/CFLAG.csv", "2,好感度\n"), ("CSV/Chara1.csv", "番号,1\n名前,A\nフラグ,好感度,10\n")];
    let ok = play("bare-ok", "", &files, "@SYSTEM_TITLE\nADDCHARA 1\nCVARSET CFLAG, \"好感度\", 7\nPRINTFORML {CFLAG:0:好感度} {CSVCFLAG(1, 2)}\nQUIT\n");
    assert!(ok.contains("7 10"), "{ok}");
    for (tag, line) in [("bare-cvarset", "CVARSET CFLAG, 好感度, 7"), ("bare-csvfn", "PRINTFORML {CSVCFLAG(1, 好感度)}")] {
        let out = play(tag, "", &files, &format!("@SYSTEM_TITLE\nADDCHARA 1\n{line}\nQUIT\n"));
        assert!(out.contains("\"好感度\"は解釈できない識別子です"), "{line}: {out}");
    }
}

#[test]
fn load_warnings_follow_the_settings() {
    let erb = "@SYSTEM_TITLE\nCALL A\nCALL NOPE\nTRYCALL ALSO_NOPE\nQUIT\n@A\nRETURN\n@LONELY\nRETURN\n@A\nRETURN\n";
    // Emuera's defaults: missing and uncalled functions ignored, no
    // duplicate warning
    let quiet = check("lw-default", "", erb);
    assert!(!quiet.contains("警告"), "{quiet}");
    let all = check(
        "lw-all",
        "関数が見つからない警告の扱い:DISPLAY\n関数が呼び出されなかった警告の扱い:DISPLAY\n同名の非イベント関数が複数定義されたとき警告する:YES\nロード時にレポートを表示する:YES\n",
        erb,
    );
    for want in [
        "警告Lv2:T.ERB:3行目:指定された関数名\"@NOPE\"は存在しません",
        "警告Lv1:T.ERB:8行目:関数\"@LONELY\"は定義されていますが一度も呼び出されません",
        "警告Lv1:T.ERB:10行目:関数\"@A\"は既に定義(ERB/T.ERBの6行目)されています",
        "全関数合計:3, 被呼出関数合計:2",
    ] {
        // Accept both T.ERB (Unix) and ERB\T.ERB (Windows keeps backslashes);
        // ERB/T.ERB appears inside the parenthesized "first defined at" note.
        let want_alt = want.replace("T.ERB:", "ERB\\T.ERB:").replace("ERB/T.ERB", "ERB\\T.ERB");
        assert!(all.contains(want) || all.contains(&want_alt), "{want:?} missing (tried {want_alt:?}):\n{all}");
    }
    assert!(!all.contains("ALSO_NOPE"), "{all}");
    // only level 2 and up shown
    let lv2 = check("lw-level", "関数が見つからない警告の扱い:DISPLAY\n関数が呼び出されなかった警告の扱い:DISPLAY\n表示する最低警告レベル:2\n", erb);
    assert!(lv2.contains("@NOPE") && !lv2.contains("@LONELY"), "{lv2}");
    // a CALLFORM: every function counts as called, as in Emuera
    let form = check("lw-callform", "関数が呼び出されなかった警告の扱い:DISPLAY\n", "@SYSTEM_TITLE\nCALLFORM A%\"\"%\nQUIT\n@A\n@LONELY\n");
    assert!(!form.contains("一度も呼び出されません"), "{form}");
}

/// システム関数の上書きを許可する off (with its warning on): a function
/// named like a built-in expression function is Emuera's error, and the
/// built-in is used.
#[test]
fn overriding_built_in_functions_follows_the_setting() {
    let erb = "@SYSTEM_TITLE\nPRINTFORML [{ABS(-3)}]\nQUIT\n@ABS(X)\n#FUNCTION\nRETURNF 42\n";
    assert!(play("ov-on", "", &[], erb).contains("[42]"));
    let off = play("ov-off", "システム関数の上書きを許可する:NO\n", &[], erb);
    assert!(off.contains("[3]") && off.contains("関数名\"ABS\"はEmueraの式中関数名として使われています"), "{off}");
}
