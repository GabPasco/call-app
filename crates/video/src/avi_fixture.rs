//! Test fixture, also included by call-app's tests: a tiny uncompressed AVI, made without
//! any encoder so it works everywhere and can have any size and length.

/// An AVI of `frames` solid-color (RGB) pictures at `fps`, with a 16-bit 48 kHz stereo
/// tone when `sound`.
pub fn avi(width: u32, height: u32, fps: u32, frames: &[[u8; 3]], sound: bool) -> Vec<u8> {
    fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend((data.len() as u32).to_le_bytes());
        v.extend(data);
        if data.len() % 2 == 1 {
            v.push(0);
        }
        v
    }
    fn list(kind: &[u8; 4], parts: &[Vec<u8>]) -> Vec<u8> {
        chunk(b"LIST", &[kind.to_vec(), parts.concat()].concat())
    }
    let le = |words: &[u32]| words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();

    let stride = (width * 3).next_multiple_of(4);
    let image_len = stride * height;
    let per_frame = 48_000 / fps;
    let streams = if sound { 2 } else { 1 };
    let count = frames.len() as u32;

    let avih = le(&[1_000_000 / fps, 0, 0, 0x10, count, 0, streams, image_len, width, height, 0, 0, 0, 0]);
    let strh = |kind: &[u8; 4], scale: u32, rate: u32, length: u32, size: u32, sample: u32| {
        [kind.as_slice(), &le(&[0, 0, 0, 0, scale, rate, 0, length, size, u32::MAX, sample, 0, 0])].concat()
    };
    let bitmap = [le(&[40, width, height]), vec![1, 0, 24, 0], le(&[0, image_len, 0, 0, 0, 0])].concat();
    let mut header = vec![
        chunk(b"avih", &avih),
        list(b"strl", &[chunk(b"strh", &strh(b"vids", 1, fps, count, image_len, 0)), chunk(b"strf", &bitmap)]),
    ];
    if sound {
        let wave = [vec![1, 0, 2, 0], le(&[48_000, 192_000]), vec![4, 0, 16, 0]].concat();
        let samples = per_frame * count;
        header.push(list(
            b"strl",
            &[chunk(b"strh", &strh(b"auds", 4, 192_000, samples, per_frame * 4, 4)), chunk(b"strf", &wave)],
        ));
    }

    let mut movi = Vec::new();
    let mut index = Vec::new();
    let mut offset = 4u32;
    for (i, [r, g, b]) in frames.iter().enumerate() {
        let mut row: Vec<u8> = [*b, *g, *r].repeat(width as usize);
        row.resize(stride as usize, 0);
        let mut parts = vec![(b"00db", row.repeat(height as usize))];
        if sound {
            let tone = (0..per_frame).flat_map(|s| {
                let t = (i as u32 * per_frame + s) as f32 / 48_000.0;
                let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            });
            parts.push((b"01wb", tone.collect()));
        }
        for (id, data) in parts {
            let c = chunk(id, &data);
            index.extend([id.to_vec(), le(&[0x10, offset, data.len() as u32])].concat());
            offset += c.len() as u32;
            movi.push(c);
        }
    }
    let body = [b"AVI ".to_vec(), list(b"hdrl", &header), list(b"movi", &movi), chunk(b"idx1", &index)].concat();
    chunk(b"RIFF", &body)
}
