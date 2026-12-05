//! RLE 编解码往返的最小复现与修正验证

use rcremote::codec;

fn roundtrip(name: &str, data: &[u8]) {
    let comp = codec::compress_fast(data);
    let back = codec::decompress_any(&comp, data.len()).expect("解压失败");
    if back == data {
        println!("  ✓ {name}: {} → {} 字节", data.len(), comp.len());
    } else {
        println!("  ✗ {name}: {} → {} 字节", data.len(), comp.len());
        // 找出第一个不同的位置
        let n = back.len().min(data.len());
        for i in 0..n {
            if back[i] != data[i] {
                println!(
                    "     首个差异 @{i}: 原始 {:02X} 还原 {:02X}（前面 {} 字节一致）",
                    data[i], back[i], i
                );
                let s = i.saturating_sub(4);
                let e = (i + 8).min(data.len());
                println!("     原始[{s}..{e}] = {:02X?}", &data[s..e]);
                let e2 = (i + 8).min(back.len());
                println!("     还原[{s}..{e2}] = {:02X?}", &back[s..e2]);
                break;
            }
        }
        if back.len() != data.len() {
            println!("     长度不符: {} vs {}", back.len(), data.len());
        }
    }
}

fn main() {
    println!("RLE 往返验证");
    // 1. 全相同
    roundtrip("全零 4096", &vec![0u8; 4096]);
    // 2. 单一长行程 + 尾部
    let mut v = vec![7u8; 2000];
    v.extend_from_slice(&[1, 2, 3, 4, 5]);
    roundtrip("长行程+尾部", &v);
    // 3. 完全随机（应走 RAW）
    let mut r = vec![0u8; 2048];
    let mut x: u32 = 12345;
    for b in r.iter_mut() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = (x & 0xFF) as u8;
    }
    roundtrip("随机 2048", &r);
    // 4. 交替模式（短行程）
    let mut a = Vec::new();
    for i in 0..2048 {
        a.push(if i % 2 == 0 { 0xAA } else { 0x55 });
    }
    roundtrip("交替 2048", &a);
    // 5. 恰好 3 字节行程（边界）
    let mut t = vec![9u8; 3];
    t.extend_from_slice(&[1, 1, 2, 2, 3, 3]);
    t.extend_from_slice(&vec![4u8; 100]);
    roundtrip("3字节行程边界", &t);
    // 6. 长度 0（退化）
    roundtrip("空", &[]);
    // 7. 单字节
    roundtrip("单字节", &[0x42]);
    // 8. 131 字节行程（0x83 上限）
    roundtrip("131 行程", &vec![1u8; 131]);
    // 9. 132 字节行程（超过上限，应拆两段）
    roundtrip("132 行程", &vec![1u8; 132]);
    // 10. 128 字面量后接行程
    let mut m = Vec::new();
    for i in 0..128 {
        m.push(i as u8);
    }
    m.extend_from_slice(&vec![0xEE; 300]);
    roundtrip("128字面量+300行程", &m);
}
