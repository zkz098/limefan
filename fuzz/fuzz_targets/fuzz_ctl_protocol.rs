#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use limefan_ctl::protocol::{CtlRequest, CtlResponse};
use limefan_ipc::framing::read_frame;

fuzz_target!(|data: &[u8]| {
    // 直接对控制面 JSON 载荷做反序列化 fuzz
    let _ = serde_json::from_slice::<CtlRequest>(data);
    let _ = serde_json::from_slice::<CtlResponse>(data);

    // 以及经过帧解码后的载荷
    let mut cursor = Cursor::new(data);
    while let Ok(Some(frame)) = read_frame(&mut cursor) {
        let _ = serde_json::from_slice::<CtlRequest>(&frame);
        let _ = serde_json::from_slice::<CtlResponse>(&frame);
    }
});
