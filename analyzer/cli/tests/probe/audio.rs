use super::*;

#[test]
fn audio_options_distinguish_unavailable_from_wrong_arguments() {
    let file = "../decode/tests/audio.mp4";
    probe(&["audio", "sample", file, "--record", "3"], 2);
    probe(
        &["audio", "frame", file, "--record", "3", "--window", "1s"],
        2,
    );
    probe(
        &["audio", "waveform", file, "--time", "1s", "--window", "2s"],
        2,
    );
    probe(
        &[
            "audio", "wav", file, "--from", "0s", "--to", "31s", "-o", "unused",
        ],
        2,
    );
    let capabilities = report(&["capabilities", "--codec", "aac"]);
    let audio = &capabilities["data"]["codecs"][0]["audio"];
    assert_eq!(audio["windows_s"], json!([1, 5, 10, 30]));
    #[cfg(not(feature = "deep-analysis"))]
    {
        assert_eq!(audio["sample"], "not_built");
        probe(&["audio", "frame", file, "--record", "3"], 4);
    }
    #[cfg(feature = "deep-analysis")]
    {
        assert_eq!(audio["sample"], "available");
        probe(&["audio", "frame", file, "--time", "0s"], 2);
        probe(
            &["audio", "sample", file, "--record", "3", "--sample", "1536"],
            2,
        );
        probe(
            &["audio", "frame", file, "--record", "3", "--channel", "255"],
            2,
        );
        probe(&["audio", "frame", HEVC, "--record", "5"], 4);
    }
}

#[cfg(feature = "deep-analysis")]
fn native_wave(file: &str, from: &str, to: &str, samples: usize) -> Vec<f32> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("decoded.wav");
    let response = report(&[
        "audio",
        "wav",
        file,
        "--track",
        "0",
        "--from",
        from,
        "--to",
        to,
        "-o",
        path.to_str().unwrap(),
    ]);
    let bytes = std::fs::read(path).unwrap();
    let (words, trailing) = bytes[58..].as_chunks::<4>();
    assert!(trailing.is_empty());
    let values: Vec<_> = words.iter().copied().map(f32::from_le_bytes).collect();
    assert_eq!(response["data"]["samples_per_channel"], samples);
    values
}

#[cfg(feature = "deep-analysis")]
#[test]
fn alac_wav_crosses_into_the_short_mixed_tail_without_rounding_the_packet_boundary() {
    let values = native_wave(
        "../decode/tests/alac-stereo-24.m4a",
        "85000us",
        "85750us",
        36,
    );
    let expected: Vec<_> = (4080..4116)
        .flat_map(|n| {
            let left = (n - 2048) * 3001;
            [left, left + (n % 197) * 181 - 8192]
        })
        .map(|v| v as f32 / 8_388_608.)
        .collect();
    assert_eq!(values, expected);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn alac_sample_inputs_match_the_two_independent_folded_tables() {
    let file = "../decode/tests/alac-stereo-24.m4a";
    let audio = report(&[
        "audio",
        "sample",
        file,
        "--record",
        "1",
        "--channel",
        "0",
        "--sample",
        "4095",
    ]);
    let data = &audio["data"];
    assert_eq!(
        data["integer_pcm"],
        json!({"value":6_143_047,"bits_per_sample":24,"native_index":4095})
    );
    assert_eq!(data["rows"].as_array().unwrap().len(), 3);
    assert!(data["rows"][0].get("sample_code").is_none());
    for (row, kind, path, start, end) in [
        (1, "low_bits", "low[8190].low_bits", 71_143, 71_151),
        (
            2,
            "golomb_residual",
            "residuals[0].sample[4095].code",
            83_787,
            83_793,
        ),
    ] {
        let path = format!("elements[0].body.data.{path}");
        let tree = report(&[
            "inspect", file, "--record", "1", "--layer", "unit", "--deep", "--path", &path,
            "--depth", "0",
        ]);
        assert_eq!(
            tree["data"]["rows"][0]["span"]["media_bits"],
            json!([start, end])
        );
        assert_eq!(
            data["rows"][row]["sample_code"],
            json!({
                "kind":kind,"samples":{"start":4095,"end":4096},
                "sources":[{"record":1,"media_bits":{"start":start,"end":end}}]
            })
        );
    }
    let hit = report(&[
        "inspect", file, "--record", "1", "--layer", "unit", "--deep", "--offset", "10473",
        "--bit", "3", "--depth", "0",
    ]);
    assert_eq!(
        hit["data"]["layers"][0]["hit"]["path"],
        "encoded.body.elements[0].body.data.residuals[0].sample[4095].code.prefix"
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn flac_coded_inputs_match_deep_inspection_across_folded_tables() {
    let file = "../decode/tests/flac-rows.mp4";
    let inspect = report(&[
        "inspect",
        file,
        "--record",
        "1",
        "--layer",
        "unit",
        "--deep",
        "--path",
        "partitions[127].sample[16383].values",
        "--depth",
        "0",
    ]);
    for (channel, start) in [(0, 29_323), (1, 49_359)] {
        let audio = report(&[
            "audio",
            "sample",
            file,
            "--record",
            "1",
            "--channel",
            &channel.to_string(),
            "--sample",
            "16383",
        ]);
        let row = &audio["data"]["rows"][0];
        assert_eq!(row["index"], channel);
        assert_eq!(audio["data"]["rows"].as_array().unwrap().len(), 1);
        assert_eq!(audio["status"], "partial");
        assert_eq!(
            row["sample_code"],
            json!({
                "kind":"rice_residual", "samples":{"start":16383,"end":16384},
                "sources":[{"record":1,"media_bits":{"start":start,"end":start+1}}]
            })
        );
        assert_eq!(
            inspect["data"]["rows"][channel]["span"]["media_bits"],
            json!([start, start + 1])
        );
    }
    let frame = report(&["audio", "frame", file, "--record", "1"]);
    assert!(frame["data"]["rows"][0].get("sample_code").is_none());
}

#[cfg(feature = "deep-analysis")]
#[test]
fn flac_integer_and_wave_exports_follow_the_same_coded_sample() {
    let file = "../decode/tests/flac-stereo-24.mp4";
    let select = |ch: &str| {
        report(&[
            "audio",
            "sample",
            file,
            "--record",
            "3",
            "--sample",
            "22",
            "--channel",
            ch,
        ])
    };
    for (ch, rows, value) in [("0", 1, 7_000_450), ("1", 2, -7_050_449)] {
        let response = select(ch);
        let data = &response["data"];
        assert_eq!(data["samples_per_channel"], 23);
        assert_eq!(
            data["integer_pcm"],
            json!({
                "value": value, "bits_per_sample": 24, "native_index": 150,
            })
        );
        assert_eq!(
            data["value"].as_f64().unwrap() as f32,
            value as f32 / 8_388_608.
        );
        assert_eq!(data["rows"].as_array().unwrap().len(), rows);
        assert_eq!(data["rows"][0]["channels"]["outputs"], json!([0, 1]));
        assert_eq!(data["rows"][0]["channels"]["kind"], "shared");
        for (i, row) in data["rows"].as_array().unwrap().iter().enumerate() {
            let (start, end) = [(11_432, 11_456), (12_014, 12_039)][i];
            assert_eq!(
                row["sample_code"],
                json!({
                    "kind":"verbatim", "samples":{"start":22,"end":23},
                    "sources":[{"record":3, "media_bits":{"start":start, "end":end}}]
                })
            );
        }
        assert_eq!(response["status"], "partial");
        if rows == 2 {
            assert_eq!(data["rows"][1]["channels"]["outputs"], json!([1]));
        }
    }
    let values = native_wave(file, "1000us", "3000us", 96);
    let expected: Vec<_> = (48..144)
        .flat_map(|i| [i * 100_003 - 8_000_000, 7_500_001 - i * 97_003])
        .map(|v| v as f32 / 8_388_608.)
        .collect();
    assert_eq!(values, expected);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn native_audio_sample_regions_retain_untrimmed_coordinates_and_bit_ranges() {
    for (file, id, count, codec) in [
        (TRAIN, "452", 1024, "AAC"),
        (
            "../decode/tests/audio.mp4",
            "1",
            1152,
            "MPEG Audio Layer III",
        ),
        ("../decode/tests/audio.mp4", "3", 1536, "AC-3"),
        ("../decode/src/test_opus.flv", "1", 960, "Opus"),
    ] {
        let r = report(&[
            "audio", "sample", file, "--record", id, "--sample", "512", "--series", "--limit", "1",
        ]);
        assert_eq!(r["data"]["probe"]["title"], codec);
        assert_eq!(r["data"]["samples_per_channel"], count);
        assert!(r["data"]["value"].is_number());
        let row = &r["data"]["rows"][0];
        assert!(row["samples"]["start"].as_u64().unwrap() <= 512);
        assert!(row["samples"]["end"].as_u64().unwrap() > 512);
        let bits = &row["sources"][0]["media_bits"];
        assert!(bits["start"].as_u64().unwrap() < bits["end"].as_u64().unwrap());
        let full = report(&["audio", "sample", file, "--record", id, "--sample", "512"]);
        let more = full["data"]["rows"].as_array().unwrap().len() > 1;
        assert_eq!(r["data"]["next_cursor"], json!(more.then_some(1)));
        assert_eq!(r["status"], "partial");
        assert!(r["data"]["probe"]["synthesis"]["history"].is_string());
        for series in row["series"].as_array().unwrap() {
            assert_eq!(
                series["values"].as_array().unwrap().len() as u64,
                series["count"].as_u64().unwrap()
            );
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn opus_gap_has_no_synthesized_sample_in_a_partially_decodable_packet() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("gap.flv");
    let flv = include_bytes!("../../../decode/src/test_opus.flv");
    // Keep the sequence header and the first enhanced audio tag. Switch
    // that packet to two VBR frames, with an empty frame before the original.
    let mut packet = flv[..308].to_vec();
    assert_eq!(&packet[64..69], b"Opus\xfc");
    packet[68] = 0xfe;
    packet.insert(69, 0);
    packet[55] += 1;
    packet.extend_from_slice(&257u32.to_be_bytes());
    std::fs::write(&input, packet).unwrap();
    for (index, measured) in [("0", false), ("960", true)] {
        let r = report(&[
            "audio",
            "sample",
            input.to_str().unwrap(),
            "--record",
            "1",
            "--channel",
            "0",
            "--sample",
            index,
        ]);
        assert_eq!(r["data"]["samples_per_channel"], 1920, "{r}");
        assert_eq!(r["data"]["value"].is_number(), measured);
        assert_eq!(r["data"]["probe"]["synthesis"].is_object(), measured);
        assert_eq!(r["data"]["rows"].as_array().unwrap().is_empty(), !measured);
        let diagnostics = r["diagnostics"].as_array().unwrap();
        assert!(diagnostics.iter().any(|d| d["code"] == "missing_samples"));
        let attribution = diagnostics
            .iter()
            .find(|d| d["code"] == "partial_audio_attribution")
            .unwrap();
        assert_eq!(attribution["synthesized"], measured, "{r}");
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn sample_pages_keep_the_output_shared_contributions_and_physical_indices() {
    let sample = |id: &str, channel: &str, cursor: &str, limit: &str| {
        report(&[
            "audio",
            "sample",
            "../decode/tests/audio.mp4",
            "--record",
            id,
            "--sample",
            "512",
            "--channel",
            channel,
            "--series",
            "--cursor",
            cursor,
            "--limit",
            limit,
        ])
    };
    for (channel, row) in [("0", 0), ("1", 1)] {
        let mp3 = sample("1", channel, "0", "1");
        let rows = mp3["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["index"], row);
        assert_eq!(
            rows[0]["channels"],
            json!({"kind":"output","outputs":[row]})
        );
        assert!(mp3["data"]["next_cursor"].is_null());
        let window = &mp3["data"]["probe"]["synthesis"]["overlap"];
        assert_eq!(window["channel"], row);
        assert_eq!(window["first_sample"], 0);
        assert!(window["previous"].is_null());
        let current = &window["current"];
        assert_eq!(
            current["value"].as_f64().unwrap() as f32,
            mp3["data"]["value"].as_f64().unwrap() as f32
        );
        let start = 436 + 59 * row;
        assert_eq!(
            current["sources"][0],
            json!({"record":1, "media_bits":{"start":start,"end":start + 59}})
        );
        assert_eq!(current["sources"][1], rows[0]["sources"][0]);
        let ac3 = sample("3", channel, "0", "2");
        assert_eq!(ac3["data"]["next_cursor"], 2);
        let rows = ac3["data"]["rows"].as_array().unwrap();
        assert_eq!(rows[0]["channels"]["kind"], "global");
        let coupling = &rows[1]["channels"];
        assert_eq!(coupling["kind"], "shared");
        assert_eq!(coupling["reason"], "Channel coupling");
        let participants = coupling["outputs"].as_array().unwrap();
        assert!(participants.contains(&json!(row)));
        assert!(!participants.contains(&json!(3)));
        let next = sample("3", channel, "2", "2");
        assert_eq!(next["data"]["rows"][0]["index"], 18 + row);
        assert_eq!(next["data"]["rows"][0]["channels"]["outputs"], json!([row]));
        assert!(next["data"]["next_cursor"].is_null());
    }
    let lfe = sample("3", "3", "0", "20");
    let rows = lfe["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["channels"]["kind"], "global");
    assert_eq!(rows[1]["channels"]["outputs"], json!([3]));
    assert_eq!(rows[1]["series"][0]["count"], 7);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn spectrum_and_channel_plots_share_the_native_sample_clock() {
    let r = report(&[
        "audio", "spectrum", TRAIN, "--record", "452", "--limit", "3",
    ]);
    assert_eq!(r["data"]["spectrum"]["bins"], 513);
    assert_eq!(r["data"]["rows"][1]["frequency_hz"], 46.875);
    assert!(r["data"]["rows"][1]["amplitude"].is_number());
    let plot = |op: &str, cursor: &str| {
        report(&[
            "audio",
            op,
            TRAIN,
            "--time",
            "6s",
            "--window",
            "1s",
            "--track",
            "1",
            "--channel",
            "1",
            "--cursor",
            cursor,
            "--limit",
            "1",
        ])
    };
    let waveform = plot("waveform", "0");
    let window = &waveform["data"]["window"];
    assert_eq!(window["samples_per_channel"], 48000);
    assert_eq!(window["selected_samples"]["start"], 24000);
    assert_eq!(window["speaker"], "FR");
    assert_eq!(
        waveform["data"]["rows"][0]["samples"],
        json!({"start":0,"end":5})
    );
    let column = plot("spectrogram", "375");
    assert_eq!(column["data"]["window"], *window);
    assert_eq!(column["data"]["rows"][0]["samples"]["start"], 24000);
    assert_eq!(
        column["data"]["rows"][0]["levels"]
            .as_array()
            .unwrap()
            .len(),
        513
    );
    let spectrum = plot("spectrum", "1");
    assert_eq!(
        spectrum["data"]["rows"][0]["level"],
        column["data"]["rows"][0]["levels"][1]
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn aac_low_delay_wav_uses_the_audible_pts_interval_and_keeps_raw_sample_coordinates() {
    let dir = tempfile::tempdir().unwrap();
    for (file, n, priming, start, end, left, right) in [
        (
            "aac-ld.mp4",
            512,
            512,
            "10666us",
            "510666us",
            0.2333107,
            -0.0831186,
        ),
        (
            "aac-ld-480.mp4",
            480,
            480,
            "10000us",
            "510000us",
            0.239372,
            -0.0926147,
        ),
        (
            "aac-eld-512.mp4",
            512,
            289,
            "6020us",
            "506020us",
            0.2141915,
            -0.0912065,
        ),
        (
            "aac-eld-480.mp4",
            480,
            273,
            "5687us",
            "505687us",
            0.200169,
            -0.0760491,
        ),
        (
            "aac-eld-sbr-512.mp4",
            512,
            288,
            "6000us",
            "506000us",
            0.218574,
            -0.0870252,
        ),
        (
            "aac-eld-sbr-480.mp4",
            480,
            272,
            "5666us",
            "505666us",
            0.226134,
            -0.0898613,
        ),
        (
            "aac-eld-ld-mps.mp4",
            1024,
            792,
            "16500us",
            "516500us",
            0.1712036,
            -0.0190125,
        ),
    ] {
        let input = format!("../decode/tests/{file}");
        let path = dir.path().join(format!("{file}.wav"));
        let wav = report(&[
            "audio",
            "wav",
            &input,
            "--track",
            "0",
            "--from",
            start,
            "--to",
            end,
            "-o",
            path.to_str().unwrap(),
        ]);
        assert_eq!(wav["data"]["samples_per_channel"], 24_000);
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(bytes.len(), 58 + 24_000 * 2 * 4);
        for (channel, expected) in [left, right].into_iter().enumerate() {
            let offset = 58 + (2 * 13177 + channel) * 4;
            let value = f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
            let tolerance = if file.contains("-ld-mps") {
                9e-5
            } else if file.contains("-sbr-") {
                5e-5
            } else {
                2e-6
            };
            assert!((value - expected).abs() < tolerance);
            let sample = report(&[
                "audio",
                "sample",
                &input,
                "--record",
                &(1 + (priming + 13177) / n).to_string(),
                "--channel",
                &channel.to_string(),
                "--sample",
                &((priming + 13177) % n).to_string(),
            ]);
            assert_eq!(sample["data"]["samples_per_channel"], n);
            assert_eq!(sample["data"]["value"].as_f64().unwrap() as f32, value);
            let parts = &sample["data"]["probe"]["synthesis"]["overlap"];
            if file.contains("-sbr-") || file.contains("-ld-mps") {
                assert!(parts.is_null());
            } else {
                assert_eq!(parts["kind"], "overlap_add");
                let head = parts["current"]["value"].as_f64().unwrap() as f32;
                let tail = parts["previous"]["value"].as_f64().unwrap_or_default() as f32;
                assert_eq!(head + tail, value);
            }
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn aac_eld_third_tail_ends_at_three_quarters_of_the_core_block() {
    for (sample, first, sources) in [("359", 0, &[3, 2, 1][..]), ("360", 360, &[3, 2][..])] {
        let r = report(&[
            "audio",
            "sample",
            "../decode/tests/aac-eld-480.mp4",
            "--record",
            "4",
            "--channel",
            "1",
            "--sample",
            sample,
            "--limit",
            "1",
            "--cursor",
            "1",
        ]);
        assert_eq!(r["status"], "partial");
        let parts = &r["data"]["probe"]["synthesis"]["overlap"];
        assert_eq!(parts["first_sample"], first);
        assert_eq!(parts["current"]["sources"][0]["record"], 4);
        let mut records = parts["previous"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|source| source["record"].as_u64().unwrap())
            .collect::<Vec<_>>();
        records.dedup();
        assert_eq!(records, sources);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn wav_is_native_float_pcm_and_keeps_the_requested_time_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    let wav = |end: &str, status: i32| {
        probe(
            &[
                "audio",
                "wav",
                TRAIN,
                "--track",
                "1",
                "--from",
                "5s",
                "--to",
                end,
                "-o",
                path.to_str().unwrap(),
                "--format",
                "json",
            ],
            status,
        )
    };
    wav("34s", 4);
    assert!(!path.exists());
    let r: Value = serde_json::from_str(&wav("8s", 0)).unwrap();
    assert_eq!(r["data"]["samples_per_channel"], 144_000);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 58 + 144_000 * 2 * 4);
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(&bytes[20..24], &[3, 0, 2, 0]);
    assert_eq!(&bytes[24..28], &48_000u32.to_le_bytes());
    let sample = report(&[
        "audio", "sample", TRAIN, "--record", "452", "--sample", "512",
    ]);
    let sample_clock = (sample["selection"]["pts_us"].as_i64().unwrap() - 5_000_000) as usize;
    let offset = 58 + 8 * ((sample_clock * 48_000 + 500_000) / 1_000_000 + 512);
    let value = f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    assert_eq!(value, sample["data"]["value"].as_f64().unwrap() as f32);
    wav("6s", 1);
    assert_eq!(bytes, std::fs::read(&path).unwrap());
}

#[cfg(feature = "deep-analysis")]
#[test]
fn overlapping_audio_clocks_require_a_start_record_for_export_and_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("repeat.flv");
    let clip = dir.path().join("clip.wav");
    let flv = include_bytes!("../../../decode/src/test_opus.flv");
    // Repeat the FLV tags after the 9-byte header and PreviousTagSize0.
    std::fs::write(&input, [&flv[..], &flv[13..]].concat()).unwrap();
    let name = input.to_str().unwrap();
    let mut wav = vec![
        "audio",
        "wav",
        name,
        "--from",
        "20ms",
        "--to",
        "60ms",
        "-o",
        clip.to_str().unwrap(),
    ];
    probe(&wav, 2);
    assert!(!clip.exists());
    wav.extend(["--record", "1"]);
    probe(&wav, 2);
    assert!(!clip.exists());
    *wav.last_mut().unwrap() = "11";
    let written = report(&wav);
    assert_eq!(written["selection"]["record"], 11);
    assert_eq!(written["data"]["samples_per_channel"], 1920);
    assert!(clip.exists());
    probe(
        &[
            "compare", "audio", name, name, "--from", "20ms", "--to", "60ms",
        ],
        2,
    );
    let diff = report(&[
        "compare",
        "audio",
        name,
        "--left-record",
        "2",
        "--right-record",
        "11",
        "--from",
        "20ms",
        "--to",
        "60ms",
    ]);
    assert_eq!(diff["selection"]["left_record"], 2);
    assert_eq!(diff["selection"]["right_record"], 11);
    assert_eq!(diff["data"]["rows"][0]["difference"]["changed"], 0);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn enhanced_audio_reports_the_decoded_programme_on_each_pcm_path() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("primary.eac3");
    let out = dir.path().join("primary.wav");
    let file = analyzer_inputs::Inputs::open_file("../decode/tests/audio.mp4").unwrap();
    let frame = file
        .frames
        .iter()
        .find(|f| {
            f.codec == analyzer_inputs::codecs::EAC3 && f.kind == analyzer_inputs::FrameKind::Audio
        })
        .unwrap();
    let sample = file.sample_bytes(frame, 4096).unwrap();
    // Add the same mono service as independent substream 1. Only the
    // substream identifier and its CRC-16 change. Clock and PCM stay mono.
    assert_eq!(sample.len(), 256);
    let mut second = sample.to_vec();
    second[2] = 0x08;
    second[254..].copy_from_slice(&[0x70, 0x80]);
    std::fs::write(&input, [sample.as_ref(), &second].concat().repeat(3)).unwrap();
    let path = input.to_str().unwrap();
    let output = out.to_str().unwrap();
    let primary = json!({"independent_substream":0,"other_substreams":"excluded"});
    for op in ["frame", "waveform", "spectrogram"] {
        let r = report(&["audio", op, path, "--record", "0", "--limit", "1"]);
        assert_eq!(r["data"]["pcm_scope"], primary);
        if op == "frame" {
            let fields = r["data"]["probe"]["fields"].as_array().unwrap();
            for id in 0..=1 {
                let layout =
                    format!("ID {id} · independent channels 1 · dependent substreams 0 · C");
                assert!(fields.contains(&json!(["Programme layout", layout])));
            }
        }
    }
    let r = report(&[
        "audio", "wav", path, "--record", "0", "--from", "0s", "--to", "0.032s", "-o", output,
    ]);
    assert_eq!(r["data"]["pcm_scope"], primary);
    assert_eq!(r["data"]["samples_per_channel"], 1536);
    assert_eq!(std::fs::read(out).unwrap().len(), 58 + 1536 * 4);
    let r = report(&[
        "compare", "audio", path, path, "--from", "0s", "--to", "0.032s",
    ]);
    assert_eq!(r["data"]["left_pcm_scope"], primary);
    assert_eq!(r["data"]["right_pcm_scope"], primary);
    assert_eq!(r["data"]["rows"][0]["difference"]["changed"], 0);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn audio_overlap_distinguishes_cold_start_from_a_previous_physical_record() {
    let read = |record, cursor| {
        report(&[
            "audio",
            "sample",
            "../decode/tests/programs.eac3",
            "--record",
            record,
            "--program",
            "1",
            "--with-dependents",
            "--channel",
            "2",
            "--sample",
            "16",
            "--limit",
            "1",
            "--cursor",
            cursor,
        ])
    };
    let cold = read("0", "0");
    let first = read("1", "0");
    let next = read("1", "1");
    let parts = &first["data"]["probe"]["synthesis"]["overlap"];
    assert_eq!(parts, &next["data"]["probe"]["synthesis"]["overlap"]);
    assert_eq!(parts["kind"], "overlap_add");
    assert_eq!(parts["current"]["sources"][0]["record"], 1);
    assert_eq!(parts["previous"]["sources"][0]["record"], 0);
    assert_eq!(parts["first_sample"], 0);
    assert!(cold["data"]["probe"]["synthesis"]["overlap"]["previous"].is_null());
    assert_eq!(
        cold["data"]["probe"]["synthesis"]["overlap"]["current"]["value"],
        cold["data"]["value"]
    );
    assert_eq!(first["status"], "partial");
}

#[cfg(feature = "deep-analysis")]
#[test]
fn transient_mix_labels_apply_only_to_the_corrected_sample_interval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transient.eac3");
    std::fs::write(
        &path,
        include_bytes!("../../../decode/tests/transient.eac3").repeat(3),
    )
    .unwrap();
    let read = |sample| {
        report(&[
            "audio",
            "sample",
            path.to_str().unwrap(),
            "--record",
            "2",
            "--channel",
            "0",
            "--sample",
            sample,
            "--limit",
            "1",
        ])
    };
    for (sample, kind) in [
        ("151", "overlap_add"),
        ("152", "time_scaling"),
        ("895", "time_scaling"),
        ("896", "overlap_add"),
    ] {
        assert_eq!(
            read(sample)["data"]["probe"]["synthesis"]["overlap"]["kind"],
            kind
        );
    }
    let r = read("428");
    let mix = &r["data"]["probe"]["synthesis"]["overlap"];
    assert_eq!(mix["current"]["value"], 0.);
    assert_eq!(mix["previous"]["value"], r["data"]["value"]);
    assert_eq!(mix["current"]["sources"][0]["record"], 1);
    assert_eq!(
        mix["previous"]["sources"][1]["media_bits"],
        json!({"start":931,"end":1184})
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn enhanced_audio_programme_routes_the_same_channels_to_probe_windows_and_wav() {
    let path = "../decode/tests/programs.eac3";
    let scope = json!({"independent_substream":1,"other_substreams":"associated_dependents"});
    let r = report(&[
        "audio",
        "frame",
        path,
        "--record",
        "0",
        "--program",
        "1",
        "--with-dependents",
    ]);
    assert_eq!(r["data"]["pcm_scope"], scope);
    assert_eq!(r["data"]["samples_per_channel"], 1536);
    let channels = r["data"]["channels"].as_array().unwrap();
    assert_eq!(
        channels
            .iter()
            .map(|c| c["speaker"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["FC", "BL", "BR"]
    );
    assert_eq!(
        r["data"]["probe"]["sources"],
        json!([
            {"record":0,"media_bits":{"start":4096,"end":6144}},
            {"record":0,"media_bits":{"start":6144,"end":9216}}
        ])
    );
    // Independent FFmpeg PCM reference at the same native sample; the two
    // rear channels share a coded block, not the front block's bit range.
    for (channel, reference, sync, start, end) in [
        ("0", -0.1247239, "2", 5004, 5449),
        ("1", -0.1036242, "3", 7422, 7881),
        ("2", 0.1246376, "3", 7422, 7881),
    ] {
        let r = report(&[
            "audio",
            "sample",
            path,
            "--record",
            "0",
            "--program",
            "1",
            "--with-dependents",
            "--channel",
            channel,
            "--sample",
            "398",
        ]);
        assert!((r["data"]["value"].as_f64().unwrap() - reference).abs() < 0.0004);
        let rows = r["data"]["rows"].as_array().unwrap();
        assert_eq!(r["status"], "partial");
        let output: usize = channel.parse().unwrap();
        let parts = &r["data"]["probe"]["synthesis"]["overlap"];
        assert_eq!(parts["channel"], output);
        assert_eq!(parts["first_sample"], 256);
        assert_eq!(parts["current"]["sources"], rows[0]["sources"]);
        let prior = &parts["previous"]["sources"][0];
        assert_eq!(prior["record"], 0);
        assert_eq!(prior["media_bits"]["end"], start);
        let sum = parts["current"]["value"].as_f64().unwrap() as f32
            + parts["previous"]["value"].as_f64().unwrap() as f32;
        assert_eq!(sum, r["data"]["value"].as_f64().unwrap() as f32);
        // Only the selected syncframe contributes a header. The stereo
        // dependency's coupling must address BL/BR, not coded slots 0/1.
        assert_eq!(rows.len(), if output == 0 { 2 } else { 3 });
        for row in rows {
            assert!(
                row["fields"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(["Sync frame", sync]))
            );
            assert_eq!(row["samples"], json!({"start":256,"end":512}));
            assert_eq!(
                row["sources"],
                json!([{"record":0,"media_bits":{"start":start,"end":end}}])
            );
        }
        assert_eq!(
            rows.last().unwrap()["channels"],
            json!({"kind":"output","outputs":[output]})
        );
        if output == 0 {
            assert_eq!(rows[0]["channels"], json!({"kind":"output","outputs":[0]}));
        } else {
            assert_eq!(
                rows[0]["channels"],
                json!({"kind":"shared","outputs":[1,2],"reason":"Shared audio block header"})
            );
            assert_eq!(
                rows[1]["channels"],
                json!({"kind":"shared","outputs":[1,2],"reason":"Channel coupling"})
            );
        }
    }
    for op in ["waveform", "spectrogram"] {
        let r = report(&[
            "audio",
            op,
            path,
            "--record",
            "1",
            "--channel",
            "2",
            "--program",
            "1",
            "--with-dependents",
            "--limit",
            "1",
        ]);
        let window = &r["data"]["window"];
        assert_eq!(r["data"]["pcm_scope"], scope);
        assert_eq!(window["samples_per_channel"], 4608);
        assert_eq!(window["speaker"], "BR");
        assert_eq!(window["selected_samples"], json!({"start":1536,"end":3072}));
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("alternate.wav");
    let r = report(&[
        "audio",
        "wav",
        path,
        "--from",
        "0s",
        "--to",
        "32ms",
        "-o",
        out.to_str().unwrap(),
        "--program",
        "1",
        "--with-dependents",
    ]);
    assert_eq!(r["data"]["pcm_scope"], scope);
    let wav = std::fs::read(out).unwrap();
    assert_eq!(wav.len(), 80 + 1536 * 3 * 4);
    assert_eq!(&wav[40..44], &0x34u32.to_le_bytes()); // FC | BL | BR
    let bytes = 80 + (398 * 3 + 2) * 4;
    assert!(
        (f32::from_le_bytes(wav[bytes..bytes + 4].try_into().unwrap()) - 0.1246376).abs() < 0.0004
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn enhanced_audio_comparison_and_errors_respect_each_programme_request() {
    let path = "../decode/tests/programs.eac3";
    let r = report(&[
        "compare",
        "audio",
        path,
        "--left-program",
        "0",
        "--right-program",
        "1",
        "--from",
        "0s",
        "--to",
        "32ms",
    ]);
    for (side, id) in [("left_pcm_scope", 0), ("right_pcm_scope", 1)] {
        assert_eq!(
            r["data"][side],
            json!({"independent_substream":id, "other_substreams":"excluded"})
        );
    }
    assert!(
        r["data"]["rows"][0]["difference"]["changed"]
            .as_u64()
            .unwrap()
            > 1400
    );
    let r = report(&[
        "compare",
        "audio",
        path,
        "--left-program",
        "1",
        "--left-with-dependents",
        "--right-program",
        "1",
        "--right-with-dependents",
        "--from",
        "0s",
        "--to",
        "96ms",
    ]);
    let rows = r["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row["difference"]["changed"] == 0));
    probe(
        &[
            "compare",
            "audio",
            path,
            "--left-program",
            "0",
            "--right-program",
            "1",
            "--right-with-dependents",
            "--from",
            "0s",
            "--to",
            "32ms",
        ],
        4,
    );
    probe(
        &["audio", "frame", path, "--record", "0", "--with-dependents"],
        2,
    );
    probe(
        &["audio", "frame", path, "--record", "0", "--program", "8"],
        4,
    );
    probe(
        &["audio", "waveform", path, "--record", "1", "--program", "2"],
        4,
    );
    probe(
        &[
            "audio",
            "frame",
            "../decode/tests/audio.mp4",
            "--record",
            "3",
            "--program",
            "0",
        ],
        4,
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("missing.wav");
    probe(
        &[
            "audio",
            "wav",
            path,
            "--program",
            "2",
            "--from",
            "0s",
            "--to",
            "32ms",
            "-o",
            out.to_str().unwrap(),
        ],
        4,
    );
    assert!(!out.exists());
}

#[cfg(feature = "deep-analysis")]
fn packet_start_bit(source: &[u8], packet: &[u8]) -> usize {
    source
        .windows(packet.len())
        .position(|w| w == packet)
        .unwrap()
        * 8
}

#[cfg(feature = "deep-analysis")]
fn audio_row<'a>(data: &'a Value, name: &str) -> &'a Value {
    data["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["label"].as_str().unwrap().starts_with(name))
        .unwrap()
}

#[cfg(feature = "deep-analysis")]
#[test]
fn usac_mps_output_keeps_both_sets_of_spatial_parameters_on_seek() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-mps.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x43, 0x62, 0x04, 0x0b, 0x22, 0x40, 0];
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x03,
        0x9d, 0xd9, 0xf0,
    ][..];
    let held = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0x05][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, held])], None);
    let a = packet_start_bit(&source, first);
    let b = packet_start_bit(&source, held);
    std::fs::write(file, source).unwrap();
    let doctor = report(&["doctor", file, "--decode", "--require-complete"]);
    assert_eq!(doctor["coverage"]["decode"]["checked"], 2);
    let sample = report(&[
        "audio",
        "sample",
        file,
        "--record",
        "2",
        "--sample",
        "1495",
        "--channel",
        "1",
    ]);
    let data = &sample["data"];
    assert!((data["value"].as_f64().unwrap() * 32768. - 1686.).abs() < 1.2);
    let parameters = &audio_row(data, "MPEG Surround 2-1-2")["sources"];
    assert_eq!(
        *parameters,
        json!([
            {"record":2, "media_bits":{"start":b + 91,"end":b + 96}},
            {"record":1, "media_bits":{"start":a + 119,"end":a + 141}}
        ])
    );
    let output = &audio_row(data, "Output PCM")["sources"];
    for source in parameters.as_array().unwrap() {
        assert!(output.as_array().unwrap().contains(source));
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn usac_delayed_qmf_distinguishes_the_two_records_and_the_active_tool() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-delay.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x61, 0, 0x8b, 0x20];
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x06, 0, 0x01, 0x91, 0xd0, 0x05, 0xd9, 0x48, 0x01,
    ][..];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x71, 0x0e, 0, 0, 0, 0, 0, 0][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, next])], None);
    let a = packet_start_bit(&source, first);
    let b = packet_start_bit(&source, next);
    std::fs::write(file, source).unwrap();
    let doctor = report(&["doctor", file, "--decode", "--require-complete"]);
    let coverage = &doctor["coverage"]["decode"];
    assert_eq!(coverage["selected"], 2);
    assert_eq!(coverage["checked"], 2);
    let sample = report(&[
        "audio", "sample", file, "--record", "2", "--sample", "1477", "--series",
    ]);
    assert_eq!(sample["status"], "partial");
    let data = &sample["data"];
    assert!((data["value"].as_f64().unwrap() * 32768. + 509.).abs() < 1.2);
    assert!(
        audio_row(data, "USAC FD")["fields"]
            .as_array()
            .unwrap()
            .contains(&json!(["QMF input", "Previous access unit"]))
    );
    assert_eq!(
        audio_row(data, "Output PCM")["sources"],
        json!([
            {"record":1, "media_bits":{"start":a + 1,"end":a + 47}},
            {"record":2, "media_bits":{"start":b + 38,"end":b + 92}}
        ])
    );

    let harmonic = &[
        0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xa4, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0, 0x80,
    ];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, harmonic])], None);
    let b = packet_start_bit(&source, harmonic);
    std::fs::write(file, source).unwrap();
    let doctor = report(&["doctor", file, "--decode", "--require-complete"]);
    let coverage = &doctor["coverage"]["decode"];
    assert_eq!(coverage["unavailable"], 0);
    assert_eq!(coverage["failed"], 0);
    assert_eq!(coverage["checked"], 2);
    let sample = report(&[
        "audio", "sample", file, "--record", "2", "--sample", "960", "--series",
    ]);
    let data = &sample["data"];
    // libxaac S16. The same input under conventional patching yields 148.
    assert!((data["value"].as_f64().unwrap() * 32768. - 26.).abs() < 1.2);
    let grid = audio_row(data, "SBR ·");
    let fields = grid["fields"].as_array().unwrap();
    assert!(fields.contains(&json!(["Transposition", "QMF harmonic"])));
    assert!(fields.contains(&json!(["Pitch in bins", "36"])));
    let output = audio_row(data, "Output PCM");
    assert_eq!(
        output["sources"],
        json!([
            {"record":1,"media_bits":{"start":a + 1,"end":a + 47}},
            {"record":2,"media_bits":{"start":b + 1,"end":b + 47}},
            {"record":2,"media_bits":{"start":b + 47,"end":b + 129}}
        ])
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn usac_sample_attributes_overlap_to_the_active_transform_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-analysis.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
    let first = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c][..];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x70][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, next])], None);
    let a = packet_start_bit(&source, first);
    let b = packet_start_bit(&source, next);
    std::fs::write(file, source).unwrap();
    let read = |id| {
        report(&[
            "audio", "sample", file, "--record", id, "--sample", "318", "--series",
        ])
    };
    let cold = read("1");
    let warm = read("2");
    assert_eq!(warm["status"], "partial");
    let p = &warm["data"]["probe"];
    assert_eq!(p["title"], "USAC");
    let overlap = &p["synthesis"]["overlap"];
    assert_eq!(overlap["kind"], "overlap_add");
    assert!(cold["data"]["probe"]["synthesis"]["overlap"]["previous"].is_null());
    let value = |term: &str| overlap[term]["value"].as_f64().unwrap() as f32;
    assert_eq!(
        value("current") + value("previous"),
        warm["data"]["value"].as_f64().unwrap() as f32
    );
    for (term, id, start, end) in [
        ("current", 2, b + 1, b + 38),
        ("previous", 1, a + 1, a + 47),
    ] {
        let input = &overlap[term]["sources"][0];
        assert_eq!(input["record"], id);
        assert_eq!(input["media_bits"]["start"], start);
        assert_eq!(input["media_bits"]["end"], end);
    }
    let row = &warm["data"]["rows"][0];
    let series = |label| {
        row["series"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["label"] == label)
            .unwrap()["values"]
            .as_array()
            .unwrap()
    };
    assert_eq!(series("Quantized coefficients")[..4], [0., 1., -3., 0.]);
    assert_eq!(series("Reconstructed spectrum").len(), 1024);
    assert_eq!(series("Inverse MDCT").len(), 2048);
    assert_eq!(
        series("Windowed block")[318].as_f64().unwrap() as f32,
        value("current")
    );
    assert_eq!(
        series("Prior overlap")[318].as_f64().unwrap() as f32,
        value("previous")
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn usac_wav_keeps_element_order_and_applies_the_edit_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ordered.m4a");
    // Every channel carries the same four spectral coefficients
    // [-13, 5, 0, 2] with gain descending by 4 per channel. The first
    // checkpoint is a direct cosine sum at coded sample 318.
    for (asc, packet, channels, mask) in [
        // C, L, R, LS, RS, LFE. Preserve this order without a WAVE mask.
        (
            [0xf9, 0x46, 0x03, 0x26, 0x30, 0x44, 0x80].as_slice(),
            [
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x14, 0x00, 0x10, 0x49, 0xe3, 0x6d, 0x38, 0x01,
                0x04, 0x9e, 0x36, 0xc1, 0x30, 0x01, 0x04, 0x9e, 0x36, 0xd2, 0x80, 0x10, 0x49, 0xe3,
                0x6d, 0x20, 0x01, 0x04, 0x9e, 0x36, 0xc0,
            ]
            .as_slice(),
            6,
            0u32,
        ),
        // Explicit L, R, C. These positions are already in mask order.
        (
            &[0xf9, 0x46, 0x03, 0x20, 0x18, 0x02, 0x22, 0x00, 0x00],
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x50, 0x00, 0x41, 0x27, 0x8d, 0xb1, 0x38, 0x01,
                0x04, 0x9e, 0x36, 0xc0,
            ],
            3,
            7,
        ),
    ] {
        std::fs::write(
            &file,
            analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[packet])], Some(78..558)),
        )
        .unwrap();
        let frame = report(&["audio", "frame", file.to_str().unwrap(), "--record", "1"]);
        assert_eq!(frame["status"], "ok");
        let rows = frame["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), channels);
        for (channel, row) in rows.iter().enumerate() {
            assert_eq!(row["channels"]["outputs"], json!([channel]));
        }
        assert!(frame["data"]["probe"]["synthesis"].get("overlap").is_none());
        let output = dir.path().join(format!("ordered-{channels}.wav"));
        // The first coded PTS is normalized to zero. The edit preserves
        // [78, 558) on its sample clock, so an earlier interval has a gap.
        let export = |from, to, status| {
            probe(
                &[
                    "audio",
                    "wav",
                    file.to_str().unwrap(),
                    "--track",
                    "0",
                    "--from",
                    from,
                    "--to",
                    to,
                    "-o",
                    output.to_str().unwrap(),
                    "--format",
                    "json",
                ],
                status,
            )
        };
        export("0s", "10ms", 4);
        assert!(!output.exists());
        let result: Value = serde_json::from_str(&export("1625us", "11625us", 0)).unwrap();
        assert_eq!(result["data"]["samples_per_channel"], 480);
        let wav = std::fs::read(output).unwrap();
        assert_eq!(&wav[20..22], &0xfffeu16.to_le_bytes());
        assert_eq!(&wav[22..24], &(channels as u16).to_le_bytes());
        assert_eq!(&wav[24..28], &48_000u32.to_le_bytes());
        assert_eq!(&wav[40..44], &mask.to_le_bytes());
        assert_eq!(&wav[72..76], b"data");
        assert_eq!(wav.len(), 80 + 480 * channels * 4);
        for channel in 0..channels {
            let offset = 80 + (240 * channels + channel) * 4;
            let sample = f32::from_le_bytes(wav[offset..offset + 4].try_into().unwrap());
            let point = report(&[
                "audio",
                "sample",
                file.to_str().unwrap(),
                "--record",
                "1",
                "--channel",
                &channel.to_string(),
                "--sample",
                "318",
            ]);
            let row = &point["data"]["rows"][0];
            assert_eq!(row["channels"]["outputs"], json!([channel]));
            let measured = &point["data"]["probe"]["synthesis"]["overlap"];
            assert_eq!(measured["current"]["sources"], row["sources"]);
            assert!(measured["previous"].is_null());
            assert_eq!(
                measured["current"]["value"].as_f64().unwrap() as f32,
                sample
            );
            let expected = -0.016308485 / (1 << channel) as f32;
            assert!(
                (sample - expected).abs() < 1e-7,
                "{channels} {channel} {sample}"
            );
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn usac_patch_capacity_is_unavailable_without_corrupting_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("patch-limit.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x81, 0, 0x0f, 0xa0];
    let au = &[0x80, 0, 0x04, 0x10, 0, 0x02, 0xd0, 0, 0, 0x58, 0];
    std::fs::write(
        file,
        analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[au])], None),
    )
    .unwrap();
    let caps = report(&["capabilities", file, "--record", "1"]);
    let record = &caps["data"]["record"];
    assert_eq!(record["deep_syntax"], "available");
    assert_eq!(record["decode"], "unsupported_configuration");
    let doctor = report(&["doctor", file, "--decode"]);
    let coverage = &doctor["coverage"]["decode"];
    assert_eq!(coverage["unavailable"], 1, "{coverage}");
    assert_eq!(coverage["failed"], 0);
    assert_eq!(
        coverage["exceptions"][0]["reason"],
        "unsupported_configuration"
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn usac_doctor_keeps_a_damaged_target_separate_from_an_unsupported_predecessor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.m4a");
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
    let lpd = &[0xc6, 0x40, 0x00, 0x30, 0x0f, 0xdb, 0xfb, 0x00][..];
    std::fs::write(
        &path,
        analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[lpd, &[0xc0]])], None),
    )
    .unwrap();
    let doctor = report(&["doctor", path.to_str().unwrap(), "--decode"]);
    let coverage = &doctor["coverage"]["decode"];
    assert_eq!(coverage["unavailable"], 1, "{coverage}");
    assert_eq!(coverage["failed"], 1);
    assert_eq!(
        coverage["exceptions"][0]["reason"],
        "unsupported_configuration"
    );
    let target = &coverage["exceptions"][1];
    assert_eq!(target["failed_record"], 2);
    assert_eq!(target["stage"], "usac.decode");
    assert_eq!(target["reason"], "audio.damaged");
}

#[test]
fn usac_fd_support_follows_the_selected_description_and_the_built_provider() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fd.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
    let first = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c][..];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x70][..];
    std::fs::write(
        file,
        analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, next])], None),
    )
    .unwrap();
    let caps = report(&["capabilities", file, "--record", "2"]);
    let expected = if cfg!(feature = "deep-analysis") {
        "available"
    } else {
        "not_built"
    };
    assert_eq!(caps["data"]["tracks"][0]["decode"], expected);
    assert_eq!(caps["data"]["record"]["decode"], expected);
    assert_eq!(caps["data"]["record"]["deep_syntax"], expected);
    #[cfg(feature = "deep-analysis")]
    {
        let decode = &report(&["doctor", file, "--decode"])["coverage"]["decode"];
        assert_eq!(decode["checked"], 2);
        assert_eq!(decode["failed"], 0);
        assert_eq!(decode["unavailable"], 0);
        let sample = report(&["audio", "sample", file, "--record", "2", "--sample", "318"]);
        let value = sample["data"]["value"].as_f64().unwrap() as f32;
        assert!((value - 0.038582068).abs() < 1e-7);
        let bytes = native_wave(file, "0s", "40000us", 1920);
        assert_eq!(bytes.len(), 1920);
        assert_eq!(bytes[1024 + 318], value);
        // A usable description with no initial entropy model is a real
        // decode failure. No implicit zero history and no WAV on failure.
        std::fs::write(
            file,
            analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[next])], None),
        )
        .unwrap();
        let decode = &report(&["doctor", file, "--decode"])["coverage"]["decode"];
        assert_eq!(decode["checked"], 1);
        assert_eq!(decode["failed"], 1);
        assert_eq!(decode["unavailable"], 0);
        let out = dir.path().join("missing.wav");
        probe(
            &[
                "audio",
                "wav",
                file,
                "--track",
                "0",
                "--from",
                "0s",
                "--to",
                "10000us",
                "-o",
                out.to_str().unwrap(),
            ],
            4,
        );
        assert!(!out.exists());
    }
}
