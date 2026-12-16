//! 离线单测用**脚本化 SPTI 传输 mock**：零真实设备接触。
//!
//! 通过 [`Scripted`] 逐条声明期望的 SCSI 传输（CDB + 方向 + 返回数据/错误），
//! 让 `probe_drive` / `read_buffer_page` / PureRead / Quiet 的所有分支
//! （身份分流、短传输、readback-first 免写、写后不匹配）都能在 `cargo test --lib`
//! 中覆盖，而**不打开任何设备句柄**。
//!
//! 只在 `#[cfg(test)]` 下编译（见 `scsi/mod.rs`）。

use super::spti::{DataDirection, SENSE_BUFFER_LENGTH, SptiError, SptiTransfer, SptiTransport};
use std::collections::VecDeque;

/// 脚本中的一次期望传输（严格按顺序匹配）。
#[derive(Debug, Clone)]
pub(crate) enum Scripted {
    /// DATA-IN：把 `data` 拷入调用方缓冲，`actual` 是模拟驱动上报的
    /// `DataTransferLength`（可故意小于缓冲长度以模拟短传输）。
    In {
        /// 期望的完整 CDB。
        cdb: Vec<u8>,
        /// 模拟设备返回的字节（长度不得超过调用方缓冲）。
        data: Vec<u8>,
        /// 模拟驱动上报的实际传输字节数（0 = 驱动未上报）。
        actual: u32,
    },
    /// DATA-OUT：期望 CDB，记录 payload 后返回成功。
    Out {
        /// 期望的完整 CDB。
        cdb: Vec<u8>,
    },
    /// 无数据阶段（如 `0xBB`）：期望 CDB，记录后返回成功。
    None {
        /// 期望的完整 CDB。
        cdb: Vec<u8>,
    },
    /// 直接返回准备好的错误（不校验 CDB，用于模拟传输层/设备失败）。
    Error(SptiError),
}

impl Scripted {
    /// DATA-IN 期望，`actual` = 返回数据长度。
    pub(crate) fn in_data(cdb: &[u8], data: Vec<u8>) -> Self {
        let actual = data.len() as u32;
        Self::In {
            cdb: cdb.to_vec(),
            data,
            actual,
        }
    }

    /// DATA-IN 期望，显式指定驱动上报的实际传输长度（用于短传输测试）。
    pub(crate) fn in_with_actual(cdb: &[u8], data: Vec<u8>, actual: u32) -> Self {
        Self::In {
            cdb: cdb.to_vec(),
            data,
            actual,
        }
    }

    /// DATA-OUT 期望。
    pub(crate) fn out(cdb: &[u8]) -> Self {
        Self::Out { cdb: cdb.to_vec() }
    }

    /// 无数据阶段期望（`0xBB` 等）。
    pub(crate) fn none(cdb: &[u8]) -> Self {
        Self::None { cdb: cdb.to_vec() }
    }

    /// 返回错误。
    pub(crate) fn error(error: SptiError) -> Self {
        Self::Error(error)
    }
}

/// 在内存中按脚本应答 SPTI 传输的假设备。
#[derive(Debug)]
pub(crate) struct MockTransport {
    path: String,
    script: VecDeque<Scripted>,
    /// 已发生的 DATA-OUT 调用 `(cdb, payload)`。
    pub(crate) writes: Vec<(Vec<u8>, Vec<u8>)>,
    /// 已发生的无数据阶段调用 CDB（`0xBB` 等写类命令）。
    pub(crate) none_calls: Vec<Vec<u8>>,
    /// 已发生的全部调用 CDB（含只读）。
    pub(crate) calls: Vec<Vec<u8>>,
}

impl MockTransport {
    /// 使用默认伪设备路径 `\\.\MOCK:`。
    pub(crate) fn new(script: Vec<Scripted>) -> Self {
        Self::with_path("\\\\.\\MOCK:", script)
    }

    /// 指定设备路径（用于断言 `DriveScsiInfo.device_path`）。
    pub(crate) fn with_path(path: &str, script: Vec<Scripted>) -> Self {
        Self {
            path: path.to_string(),
            script: script.into(),
            writes: Vec::new(),
            none_calls: Vec::new(),
            calls: Vec::new(),
        }
    }

    /// 剩余未消费的脚本条数。
    pub(crate) fn remaining(&self) -> usize {
        self.script.len()
    }

    /// 断言脚本全部按序消费完（没有多余/缺少的传输）。
    pub(crate) fn assert_finished(&self) {
        assert!(
            self.script.is_empty(),
            "MockTransport 脚本未消费完，还剩 {} 条：{:?}",
            self.script.len(),
            self.script
        );
    }

    /// 已发生的「写类」命令数（DATA-OUT + 无数据阶段）。
    pub(crate) fn write_like_calls(&self) -> usize {
        self.writes.len() + self.none_calls.len()
    }

    fn next(&mut self) -> Scripted {
        self.script.pop_front().unwrap_or_else(|| {
            panic!(
                "MockTransport 脚本已耗尽，但收到 CDB {:?}",
                self.calls.last()
            )
        })
    }
}

impl SptiTransport for MockTransport {
    fn device_path(&self) -> &str {
        &self.path
    }

    fn transfer(
        &mut self,
        cdb: &[u8],
        direction: DataDirection,
        data: &mut [u8],
    ) -> Result<SptiTransfer, SptiError> {
        self.calls.push(cdb.to_vec());
        let success = |data_transfer_length: u32, bytes_returned: u32| SptiTransfer {
            scsi_status: 0,
            data_transfer_length,
            bytes_returned,
            sense: [0u8; SENSE_BUFFER_LENGTH],
        };
        match self.next() {
            Scripted::In {
                cdb: expected,
                data: response,
                actual,
            } => {
                assert_eq!(
                    direction,
                    DataDirection::In,
                    "mock: 期望 DATA-IN，实际 {direction:?}（CDB={cdb:02X?}）"
                );
                assert_eq!(cdb, expected.as_slice(), "mock: DATA-IN CDB 不匹配");
                assert!(
                    response.len() <= data.len(),
                    "mock: 响应 {} 字节超过调用方缓冲 {} 字节",
                    response.len(),
                    data.len()
                );
                data[..response.len()].copy_from_slice(&response);
                Ok(success(actual, response.len() as u32))
            }
            Scripted::Out { cdb: expected } => {
                assert_eq!(
                    direction,
                    DataDirection::Out,
                    "mock: 期望 DATA-OUT，实际 {direction:?}（CDB={cdb:02X?}）"
                );
                assert_eq!(cdb, expected.as_slice(), "mock: DATA-OUT CDB 不匹配");
                self.writes.push((cdb.to_vec(), data.to_vec()));
                Ok(success(data.len() as u32, data.len() as u32))
            }
            Scripted::None { cdb: expected } => {
                assert_eq!(
                    direction,
                    DataDirection::None,
                    "mock: 期望无数据阶段，实际 {direction:?}（CDB={cdb:02X?}）"
                );
                assert_eq!(cdb, expected.as_slice(), "mock: 无数据 CDB 不匹配");
                assert!(data.is_empty(), "mock: 无数据阶段不允许携带缓冲");
                self.none_calls.push(cdb.to_vec());
                Ok(success(0, 0))
            }
            Scripted::Error(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_records_writes_and_rejects_out_of_order_calls() {
        let read_cdb = [0x12u8, 0, 0, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0];
        let write_cdb = [0x3Bu8, 1, 0xFA, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let mut mock = MockTransport::new(vec![
            Scripted::in_data(&read_cdb, vec![0x05; 36]),
            Scripted::out(&write_cdb),
            Scripted::none(&write_cdb),
        ]);
        let (data, transfer) = mock.read(&read_cdb, 36).unwrap();
        assert_eq!(data.len(), 36);
        assert_eq!(transfer.data_transfer_length, 36);
        mock.write(&write_cdb, &[1, 2, 3]).unwrap();
        mock.execute(&write_cdb).unwrap();
        assert_eq!(mock.writes.len(), 1);
        assert_eq!(mock.writes[0].1, vec![1, 2, 3]);
        assert_eq!(mock.none_calls.len(), 1);
        assert_eq!(mock.write_like_calls(), 2);
        mock.assert_finished();
    }

    #[test]
    fn mock_short_actual_is_reported_to_caller() {
        let cdb = [0x3Cu8, 1, 0xF4, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let mut mock = MockTransport::new(vec![Scripted::in_with_actual(&cdb, vec![0; 8], 8)]);
        let (data, transfer) = mock.read(&cdb, 256).unwrap();
        assert_eq!(data.len(), 256);
        assert_eq!(transfer.data_transfer_length, 8);
    }
}
