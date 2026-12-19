//! Native Mozilla Firefox Profiler (`profiler.firefox.com`) processed profile exporter.

use std::{collections::HashMap, time::SystemTime};

use fxprof_processed_profile::{
    CategoryColor, CategoryHandle, CategoryPairHandle, CpuDelta, Frame, FrameFlags, FrameInfo,
    Profile, SamplingInterval, Timestamp,
};

use super::classifier::classify_symbol_module;

pub(crate) type ThreadStackSamples = Vec<(Vec<String>, u64)>;
pub(crate) type PerThreadStacks = HashMap<(u32, String), ThreadStackSamples>;

pub(crate) fn build_firefox_profile_json(
    duration_ms: u64,
    hz: u32,
    per_thread_stacks: &PerThreadStacks,
) -> serde_json::Result<serde_json::Value> {
    let mut profile = Profile::new(
        "yam_server",
        SystemTime::now().into(),
        SamplingInterval::from_hz(hz as f32),
    );
    profile.set_os_name(std::env::consts::OS);

    let cat_crypto: CategoryPairHandle = profile
        .add_category("SRTP / DTLS Crypto", CategoryColor::Red)
        .into();
    let cat_webrtc: CategoryPairHandle = profile
        .add_category("WebRTC (WHIP/WHEP)", CategoryColor::LightBlue)
        .into();
    let cat_rtp: CategoryPairHandle = profile
        .add_category("RTP / RTCP", CategoryColor::Blue)
        .into();
    let cat_rtmp: CategoryPairHandle = profile.add_category("RTMP", CategoryColor::Orange).into();
    let cat_rtsp: CategoryPairHandle = profile.add_category("RTSP", CategoryColor::Purple).into();
    let cat_http: CategoryPairHandle = profile
        .add_category("HTTP / FLV / REST", CategoryColor::Magenta)
        .into();
    let cat_mp4: CategoryPairHandle = profile
        .add_category("MP4 / CMAF", CategoryColor::Orange)
        .into();
    let cat_hls: CategoryPairHandle = profile
        .add_category("HLS / LL-HLS", CategoryColor::Green)
        .into();
    let cat_dash: CategoryPairHandle = profile
        .add_category("DASH / LL-DASH", CategoryColor::Blue)
        .into();
    let cat_moq: CategoryPairHandle = profile
        .add_category("MoQ (QUIC/WT)", CategoryColor::LightBlue)
        .into();
    let cat_hub: CategoryPairHandle = profile
        .add_category("StreamCenter Hub", CategoryColor::Green)
        .into();
    let cat_codec: CategoryPairHandle = profile
        .add_category("A/V Codecs & Wire", CategoryColor::Yellow)
        .into();
    let cat_ice: CategoryPairHandle = profile
        .add_category("STUN / TURN", CategoryColor::LightGreen)
        .into();
    let cat_tokio: CategoryPairHandle = profile
        .add_category("Tokio & Socket I/O", CategoryColor::Gray)
        .into();
    let cat_obs: CategoryPairHandle = profile
        .add_category("Observability", CategoryColor::Brown)
        .into();
    let cat_other: CategoryPairHandle = CategoryHandle::OTHER.into();

    let category_for_sym = |sym: &str| -> CategoryPairHandle {
        match classify_symbol_module(sym).map(|m| m.0) {
            Some("crypto") => cat_crypto,
            Some("webrtc") => cat_webrtc,
            Some("rtp") => cat_rtp,
            Some("rtmp") => cat_rtmp,
            Some("rtsp") => cat_rtsp,
            Some("http") => cat_http,
            Some("mp4") => cat_mp4,
            Some("hls") => cat_hls,
            Some("dash") => cat_dash,
            Some("moq") => cat_moq,
            Some("streamcenter") => cat_hub,
            Some("codec") => cat_codec,
            Some("ice_turn") => cat_ice,
            Some("tokio") => cat_tokio,
            Some("observability") => cat_obs,
            _ => cat_other,
        }
    };

    let pid = std::process::id();
    let start_ts = Timestamp::from_millis_since_reference(0.0);
    let end_ts = Timestamp::from_millis_since_reference(duration_ms.max(100) as f64);
    let process = profile.add_process("yam_server", pid, start_ts);
    profile.set_process_end_time(process, end_ts);

    let mut sorted_threads: Vec<_> = per_thread_stacks.iter().collect();
    sorted_threads.sort_by(|a, b| {
        let sa: u64 = a.1.iter().map(|x| x.1).sum();
        let sb: u64 = b.1.iter().map(|x| x.1).sum();
        sb.cmp(&sa)
    });

    let sample_cpu_delta = CpuDelta::from_micros((1_000_000 / hz.max(1) as u64).max(100));
    let span_ms = duration_ms.max(100) as f64;

    for (idx, ((tid, tname), stacks)) in sorted_threads.into_iter().enumerate() {
        let th = profile.add_thread(process, *tid, start_ts, idx == 0);
        profile.set_thread_name(th, tname);
        profile.set_thread_end_time(th, end_ts);
        profile.add_initial_visible_thread(th);
        profile.add_initial_selected_thread(th);

        let thread_total: u64 = stacks.iter().map(|(_, c)| *c).sum();
        let expand_individual = thread_total <= 5_000;
        let step_ms = if expand_individual {
            span_ms / (thread_total.max(1) as f64)
        } else {
            span_ms / (stacks.len().max(1) as f64)
        };

        let mut cur_ms = 0.0;
        for (root_to_leaf, count) in stacks {
            let frame_infos: Vec<FrameInfo> = root_to_leaf
                .iter()
                .map(|sym| FrameInfo {
                    frame: Frame::Label(profile.intern_string(sym)),
                    category_pair: category_for_sym(sym),
                    flags: FrameFlags::empty(),
                })
                .collect();
            let stack_handle = profile.intern_stack_frames(th, frame_infos.into_iter());

            if expand_individual {
                for _ in 0..*count {
                    cur_ms += step_ms;
                    profile.add_sample(
                        th,
                        Timestamp::from_millis_since_reference(cur_ms.min(span_ms)),
                        stack_handle,
                        sample_cpu_delta,
                        1,
                    );
                }
            } else {
                cur_ms += step_ms;
                profile.add_sample(
                    th,
                    Timestamp::from_millis_since_reference(cur_ms.min(span_ms)),
                    stack_handle,
                    sample_cpu_delta,
                    (*count).min(i32::MAX as u64) as i32,
                );
            }
        }
    }

    serde_json::to_value(&profile)
}
