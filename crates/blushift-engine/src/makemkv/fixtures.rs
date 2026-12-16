//! 测试夹具：**手工构造/实测抄录**的 robot 输出（**不访问光驱**）。
//!
//! 来源：
//! - 实测：`EMPTY_TRAY_WIN`（BDR-211M 空托盘，Windows，
//!   MSG 文本为中文——用于覆盖本地化/UTF-8/TCOUNT/DRV 7 字段）；
//! - `arm_wiki/MakeMKV-Codes.md` 的字段表与示例：
//!   `BD_INFO`（正常 BD 标题列表、SINFO 音轨/字幕、假标题 MSG）；
//! - 官方 `usage.txt` 的进度行格式：`PROGRESS`。
//!
//! 注意：`MSG:3026`（假标题消息的 code）是**占位值**——真实 code 待 M0 光驱窗口
//! 实测确认（r2 未决疑点 4）；夹具只用于验证文本匹配与模型打标，不依赖该 code。

use crate::makemkv::model::DiscInfo;
use crate::makemkv::parser::{RobotEvent, RobotParser};

/// 实测：BDR-211M **空托盘**（Windows、中文 UI）的完整
/// `makemkvcon -r info disc:0` 输出（19 行；DRV 1..15 为不存在盘位）。
pub(crate) const EMPTY_TRAY_WIN: &str = r##"MSG:1005,0,1,"MakeMKV v2.0.0 win(x64-release) 已启动","%1 已启动","MakeMKV v2.0.0 win(x64-release)"
DRV:0,0,999,0,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","","F:"
DRV:1,256,999,0,"","",""
DRV:2,256,999,0,"","",""
DRV:3,256,999,0,"","",""
DRV:4,256,999,0,"","",""
DRV:5,256,999,0,"","",""
DRV:6,256,999,0,"","",""
DRV:7,256,999,0,"","",""
DRV:8,256,999,0,"","",""
DRV:9,256,999,0,"","",""
DRV:10,256,999,0,"","",""
DRV:11,256,999,0,"","",""
DRV:12,256,999,0,"","",""
DRV:13,256,999,0,"","",""
DRV:14,256,999,0,"","",""
DRV:15,256,999,0,"","",""
MSG:5010,0,0,"打开光盘失败","打开光盘失败"
TCOUNT:0"##;

/// 正常 BD 标题列表（3 个标题：正片 / 花絮 / 疑似假标题），含音轨/字幕 SINFO、
/// 假标题 MSG。字段值参考 `MakeMKV-Codes.md` 的 BD 示例。
pub(crate) const BD_INFO: &str = r##"MSG:1005,0,1,"MakeMKV v2.0.0 win(x64-release) started","%1 started","MakeMKV v2.0.0 win(x64-release)"
MSG:1011,0,0,"Using LibreDrive mode","Using LibreDrive mode"
DRV:0,2,999,12,"BD-RE PIONEER BD-RW   BDR-UD04 1.14 FAKE00000002","THE_MATRIX","F:"
DRV:1,1,999,0,"BD-RE HL-DT-ST BD-RE  WH16NS60 1.02","","G:"
DRV:2,256,999,0,"","",""
DRV:3,2,999,1,"DVD-ROM TEAC DVD-ROM DV28SV R.0C","WRATH_OF_THE_TITANS","D:"
TCOUNT:3
CINFO:1,6209,"Blu-ray disc"
CINFO:2,0,"The Matrix"
CINFO:28,0,"eng"
CINFO:29,0,"English"
CINFO:32,0,"THE_MATRIX"
TINFO:0,2,0,"The Matrix"
TINFO:0,8,0,"24"
TINFO:0,9,0,"2:16:18"
TINFO:0,10,0,"32.4 GB"
TINFO:0,11,0,"34789367808"
TINFO:0,16,0,"00800.mpls"
TINFO:0,25,0,"1"
TINFO:0,26,0,"262"
TINFO:0,27,0,"The_Matrix_t00.mkv"
TINFO:0,28,0,"eng"
TINFO:0,29,0,"English"
TINFO:0,30,0,"The Matrix - 24 chapter(s) , 32.4 GB"
SINFO:0,0,1,6201,"Video"
SINFO:0,0,5,0,"V_MPEG4/ISO/AVC"
SINFO:0,0,6,0,"V_MPEG4/ISO/AVC"
SINFO:0,0,13,0,"9.6 Mb/s"
SINFO:0,0,19,0,"1920x1080"
SINFO:0,0,20,0,"16:9"
SINFO:0,0,21,0,"23.976"
SINFO:0,1,1,6202,"Audio"
SINFO:0,1,5,0,"A_DTS"
SINFO:0,1,6,0,"DTS-HD Master Audio"
SINFO:0,1,13,0,"1536 kb/s"
SINFO:0,1,28,0,"eng"
SINFO:0,1,29,0,"English"
SINFO:0,1,30,0,"DTS-HD Master Audio"
SINFO:0,1,42,5088,"( Lossless conversion )"
SINFO:0,2,1,6203,"Subtitles"
SINFO:0,2,5,0,"S_HDMV/PGS"
SINFO:0,2,28,0,"eng"
SINFO:0,2,29,0,"English"
SINFO:0,3,1,6202,"Audio"
SINFO:0,3,5,0,"A_AC3"
SINFO:0,3,28,0,"jpn"
SINFO:0,3,29,0,"Japanese"
TINFO:1,2,0,"Behind the Scenes"
TINFO:1,8,0,"3"
TINFO:1,9,0,"0:12:05"
TINFO:1,10,0,"1.2 GB"
TINFO:1,11,0,"1288490188"
TINFO:1,16,0,"00801.mpls"
TINFO:1,26,0,"262"
TINFO:1,27,0,"The_Matrix_t01.mkv"
TINFO:2,2,0,"Fake Title"
TINFO:2,8,0,"1"
TINFO:2,9,0,"0:02:11"
TINFO:2,10,0,"98 MB"
TINFO:2,11,0,"102760448"
TINFO:2,16,0,"00500.mpls"
TINFO:2,26,0,"262"
TINFO:2,27,0,"The_Matrix_t02.mkv"
SINFO:2,0,1,6201,"Video"
SINFO:2,0,5,0,"V_MPEG2"
MSG:3026,0,3,"Title #2 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title","Title #%1 declared length is %2 while its real length is %3 - assuming fake title","2","0:02:11","1:47:23"
MSG:3026,0,1,"Fake cells occupy 78% of the title - assuming fake title","Fake cells occupy %1%% of the title - assuming fake title","78""##;

/// 多光驱/多种 DRV 形态：Windows 盘符字段、Linux `/dev/srN`、6 字段旧形态、
/// 空盘位（256）、托盘开（1）、加载中（3）、`\\.\E:` 设备名。
pub(crate) const DRV_MULTI: &str = r##"DRV:0,2,999,12,"BD-RE PIONEER BD-RW   BDR-UD04 1.14 FAKE00000002","THE_MATRIX","F:"
DRV:1,1,999,0,"BD-RE HL-DT-ST BD-RE  WH16NS60 1.02","","G:"
DRV:2,256,999,0,"","",""
DRV:3,2,999,1,"DVD-ROM TEAC DVD-ROM DV28SV R.0C","WRATH_OF_THE_TITANS","D:"
DRV:4,2,999,12,"BD-RE ASUS BW-16D1HT 3.10","NO_PATH_DISC"
DRV:5,2,999,28,"BD-RE LG BH16NS40 1.05","UHD_DISC","\\\\.\\E:"
DRV:6,3,999,12,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","LOADING_DISC","H:"
DRV:7,2,999,12,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","LINUX_DISC","/dev/sr0""##;

/// 进度行（`mkv`/`backup` 转换阶段；`max` 为进度条最大常量，实测常见 65535）。
pub(crate) const PROGRESS: &str = r##"PRGC:5014,0,"Saving 1 titles into directory F:\\Video"
PRGT:5014,0,"Saving 1 titles into directory F:\\Video"
PRGV:0,0,65535
PRGV:16384,32768,65535
PRGV:65535,65535,65535"##;

/// 假标题 `MSG` **先于** TINFO 到达（MakeMKV 扫描期的真实顺序风险）。
/// 两个标题时 MSG 先到：不得因此创建占位标题，也不得归给「当时唯一的第一个」。
pub(crate) const FAKE_MSG_BEFORE_TINFO: &str = r##"MSG:3026,0,3,"Title #1 declared length is 0:02:11 while its real length is 1:47:23 - assuming fake title","Title #%1 declared length is %2 while its real length is %3 - assuming fake title","1","0:02:11","1:47:23"
TCOUNT:2
CINFO:1,6209,"Blu-ray disc"
CINFO:2,0,"Out Of Order"
TINFO:0,2,0,"Main Feature"
TINFO:0,8,0,"24"
TINFO:0,9,0,"1:30:00"
TINFO:0,11,0,"20000000000"
TINFO:0,16,0,"00800.mpls"
TINFO:1,2,0,"Fake Title"
TINFO:1,8,0,"1"
TINFO:1,9,0,"0:02:11"
TINFO:1,16,0,"00500.mpls""##;

/// 未指明标题的报告早于 TINFO 到达。
pub(crate) const FAKE_MSG_FIRST_SINGLE_TITLE: &str = r##"MSG:3026,0,1,"Fake cells occupy 90% of the title - assuming fake title","Fake cells occupy %1%% of the title - assuming fake title","90"
TCOUNT:1
TINFO:0,2,0,"Feature"
TINFO:0,8,0,"20"
TINFO:0,9,0,"1:40:00"
TINFO:0,16,0,"00002.mpls""##;

/// 本地化 `CINFO:1`（中文文本、未知 code）+ 多光驱：`media_kind()` 必须按
/// `disc_id` 匹配到第二台 BD 光驱，而不是固定取第一台 DVD 光驱。
pub(crate) const MULTI_DRIVE_CN: &str = r##"DRV:0,2,999,1,"DVD-ROM TEAC DVD-ROM DV28SV R.0C","SOME_DVD","D:"
DRV:1,2,999,4,"BD-RE PIONEER BD-RW   BDR-211M 1.53 FAKE00000001","UHD_DISC","F:"
CINFO:1,0,"蓝光光盘"
CINFO:2,0,"UHD Disc"
CINFO:32,0,"UHD_DISC"
TCOUNT:0"##;

/// `MSG:5004` 完成汇总：2 保存 / 1 失败（用于严重级别提升测试）。
pub(crate) const RIP_SUMMARY_PARTIAL_FAILURE: &str =
    r##"MSG:5004,0,2,"2 titles saved, 1 failed","%1 titles saved, %2 failed","2","1""##;

/// 未收录 code 的失败消息（LibreDrive/AACS 类），靠 `MSG.flags` 的失败位兜底。
pub(crate) const UNKNOWN_FAILURE_MSG: &str = r##"MSG:5099,2,0,"The volume key is unknown for this disc - video can't be decrypted","The volume key is unknown for this disc - video can't be decrypted""##;

/// 异常行集合：全部应被容错（不 panic、计入 `unknown_lines`）。
pub(crate) const ABNORMAL: &str = r##"this line has no colon at all
MSG:not-a-number,0,1,"x","%1","x"
MSG:1005,0,1
TINFO:0
TINFO:0,2
CINFO:1,6209
SINFO:0,0,1
TCOUNT:
PRGV:1,2
DRV:0,1,2
PRGC:1,0
random:1,2,3"##;

/// 转义与 UTF-8：引号内逗号、`\"` 转义、`\\` 转义、中文文本。
pub(crate) const ESCAPES: &str = r##"MSG:3307,0,2,"File 00001.m2ts, \"Main Feature\" added","File %1 was added as title #%2","00001.m2ts","Main Feature"
CINFO:2,0,"Comma, inside: quoted \"name\" and F:\\Path"
CINFO:2,0,"中文片名：测试，含逗号""##;

/// 单个标题 + 「Fake cells occupy」消息（无 `Title #N`，用于验证不猜测标题归属）。
pub(crate) const SINGLE_TITLE_FAKE_CELLS: &str = r##"TCOUNT:1
CINFO:1,6209,"Blu-ray disc"
CINFO:2,0,"Single Title Disc"
TINFO:0,2,0,"Feature"
TINFO:0,8,0,"20"
TINFO:0,9,0,"1:40:00"
TINFO:0,11,0,"20000000000"
TINFO:0,16,0,"00002.mpls"
TINFO:0,27,0,"Single_Title_t00.mkv"
MSG:3026,0,1,"Fake cells occupy 90% of the title - assuming fake title","Fake cells occupy %1%% of the title - assuming fake title","90""##;

/// 逐行喂入解析器（按 `\n` 切行；CRLF 由解析器再剥 `\r`）。
pub(crate) fn push_all(parser: &mut RobotParser, text: &str) -> Vec<RobotEvent> {
    let mut events = Vec::new();
    for line in text.split('\n') {
        events.extend(parser.push_line(line));
    }
    events
}

/// 解析夹具为（[`DiscInfo`], 事件列表, 解析器）。
pub(crate) fn parse_disc(text: &str) -> (DiscInfo, Vec<RobotEvent>, RobotParser) {
    let mut parser = RobotParser::new();
    let events = push_all(&mut parser, text);
    let disc = DiscInfo::from_events(&events);
    (disc, events, parser)
}
