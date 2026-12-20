use analyzer_inputs::demo::{build_demo_flv_bytes, build_demo_flv_from_h264_annexb};
use openh264::{encoder::Encoder, formats::YUVSlices};
use tokio_util::bytes::Bytes;

const DEMO_WIDTH: usize = 320;
const DEMO_HEIGHT: usize = 192;

/// Build a real OpenH264-encoded colorful multi-GOP FLV stream (320×192) wrapped in a full
/// container with AAC audio, `onMetaData`, `AVCDecoderConfigurationRecord`, and an intentional
/// mid-GOP anomaly so Stage pixel inspection, YUV histograms, Error Propagation, and WireInspect
/// all work out of the box on launch.
pub fn build_decodable_demo_flv_bytes() -> Bytes {
    let encode_gop = |start_frame: usize, count: usize| -> Option<Vec<Bytes>> {
        let mut encoder = Encoder::new().ok()?;
        let mut frames = Vec::with_capacity(count);
        for offset in 0..count {
            let (y, u, v) = render_pattern_yuv420(start_frame + offset);
            let slices = YUVSlices::new(
                (&y, &u, &v),
                (DEMO_WIDTH, DEMO_HEIGHT),
                (DEMO_WIDTH, DEMO_WIDTH / 2, DEMO_WIDTH / 2),
            );
            let bs = encoder.encode(&slices).ok()?;
            let mut au = Vec::new();
            bs.write_vec(&mut au);
            frames.push(Bytes::from(au));
        }
        Some(frames)
    };

    let Some(gop1) = encode_gop(0, 5) else {
        return build_demo_flv_bytes();
    };
    let Some(gop2) = encode_gop(5, 3) else {
        return build_demo_flv_bytes();
    };

    build_demo_flv_from_h264_annexb(&gop1, &gop2)
}

fn render_pattern_yuv420(frame_idx: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // 8 SMPTE-inspired color bars: (Y, U, V)
    const BARS: [(u8, u8, u8); 8] = [
        (235, 128, 128), // White
        (210, 16, 146),  // Yellow
        (170, 166, 16),  // Cyan
        (145, 54, 34),   // Green
        (106, 202, 222), // Magenta
        (81, 90, 240),   // Red
        (41, 240, 110),  // Blue
        (32, 128, 128),  // Dark slate
    ];

    let w = DEMO_WIDTH;
    let h = DEMO_HEIGHT;
    let uv_w = w / 2;
    let uv_h = h / 2;

    let mut y = vec![16u8; w * h];
    let mut u = vec![128u8; uv_w * uv_h];
    let mut v = vec![128u8; uv_w * uv_h];

    let bar_h = (h * 3) / 4;
    let bar_w = w / BARS.len();

    // Moving bright square marker across the frame
    let box_size = 36usize;
    let box_x = ((frame_idx * 34) + 20).min(w.saturating_sub(box_size + 8));
    let box_y = if frame_idx >= 5 { 96 } else { 44 };
    let marker_yuv = if frame_idx >= 5 {
        (230u8, 180u8, 40u8) // GOP 2 cyan-white highlight
    } else {
        (225u8, 40u8, 210u8) // GOP 1 amber-coral highlight
    };

    for row in 0..h {
        for col in 0..w {
            let in_marker =
                row >= box_y && row < box_y + box_size && col >= box_x && col < box_x + box_size;
            let (py, pu, pv) = if in_marker {
                marker_yuv
            } else if row < bar_h {
                let idx = (col / bar_w).min(BARS.len() - 1);
                BARS[idx]
            } else {
                // Bottom luma gradient ramp
                let ramp = (16 + ((col * 219) / w.max(1))) as u8;
                (ramp, 128, 128)
            };
            y[row * w + col] = py;
            if row % 2 == 0 && col % 2 == 0 {
                let uv_idx = (row / 2) * uv_w + (col / 2);
                u[uv_idx] = pu;
                v[uv_idx] = pv;
            }
        }
    }

    (y, u, v)
}

pub fn example() -> analyzer_core::AnalyzerResult<(&'static str, analyzer_core::AnalysisSession)> {
    let demo = analyzer_inputs::demo::http_flv_demo(build_decodable_demo_flv_bytes())?;
    Ok(("demo.flv (built-in HTTP)", demo))
}
