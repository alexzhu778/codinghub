use js_blank::is_js_blank;

fn main() {
    let mut buf = [0_u8; 4];
    for cp in 0x0000_u32..=0xFFFF_u32 {
        if (0xD800..=0xDFFF).contains(&cp) {
            continue;
        }
        if let Some(ch) = char::from_u32(cp) {
            let s = ch.encode_utf8(&mut buf);
            let blank = u8::from(is_js_blank(s));
            println!("{cp:04X} {blank}");
        }
    }
}
