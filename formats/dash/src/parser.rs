//! Single-source ISO/IEC 23009-1 MPEG-DASH MPD XML cursor parser backed by `wire_codec::TextCursor`.

use wire_codec::{
    FieldSpec, InspectLabel, TextCursor, TextInspect,
    xml::{StartTag, XmlReader, unescape},
};

use crate::{
    errors::{DashFormatError, DashFormatResult},
    mpd::Mpd,
    types::{
        AdaptationSet, ContentType, IsoDuration, Latency, MpdType, Period, Representation,
        SegmentTemplate, SegmentTimelineEntry, ServiceDescription, UtcTiming,
    },
};

/// Maximum allowed total XML element nesting depth across known MPD elements and skipped extensions.
pub const MAX_XML_DEPTH: usize = 64;

/// Parse an MPEG-DASH / LL-DASH XML MPD on the zero-overhead production path (`PlainTextReader`).
pub fn parse_mpd(input: &str) -> DashFormatResult<Mpd> {
    <Mpd as TextInspect>::parse_text(input)
}

/// Single normative cursor-based MPD XML parser shared by production parsing
/// (`PlainTextReader`) and byte-accurate `SyntaxTree` inspection (`InspectTextReader`).
pub fn decode_mpd_cursor<'a, C: TextCursor<'a>>(c: &mut C) -> DashFormatResult<Mpd> {
    let initial_rem = c.remaining_str();
    let mut xml = XmlReader::new(initial_rem, MAX_XML_DEPTH, Mpd::F.xml_decl, Mpd::F.comment);
    let result = decode_mpd_inner(c, &mut xml);
    let consumed = initial_rem.len().saturating_sub(xml.remaining().len());
    c.take_bytes(consumed)?;
    result
}

fn decode_mpd_inner<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
) -> DashFormatResult<Mpd> {
    let Some(root_tag) = xml.next_child(c, Mpd::F.unknown_element)? else {
        return Err(DashFormatError::MissingRootMpd);
    };
    if root_tag.local_name() != "MPD" {
        c.try_map_str::<(), _, _>(Mpd::F.mpd_type, root_tag.name, |_| {
            Err(DashFormatError::UnexpectedTag {
                expected: "MPD",
                found: root_tag.name.to_owned(),
            })
        })?;
        unreachable!()
    }

    let mut mpd_type = None;
    let mut profiles = None;
    let mut min_buffer_time = None;
    let mut media_presentation_duration = None;
    let mut availability_start_time = None;
    let mut publish_time = None;
    let mut minimum_update_period = None;
    let mut time_shift_buffer_depth = None;
    let mut suggested_presentation_delay = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &root_tag.attrs {
        match attr.name {
            "xmlns" => {}
            _ if attr.name.starts_with("xmlns:") => {}
            "type" => {
                mpd_type = Some(c.try_map_str(Mpd::F.mpd_type, attr.value, MpdType::parse)?)
            }
            "profiles" => {
                profiles = Some(record_unescaped_str(c, Mpd::F.profiles, attr.value)?);
            }
            "minBufferTime" => {
                min_buffer_time = Some(c.scope_str(Mpd::F.min_buffer_time, attr.value, |sc| {
                    IsoDuration::decode_from_cursor(sc, attr.value)
                })?);
            }
            "mediaPresentationDuration" => {
                media_presentation_duration = Some(c.scope_str(
                    Mpd::F.media_presentation_duration,
                    attr.value,
                    |sc| IsoDuration::decode_from_cursor(sc, attr.value),
                )?);
            }
            "availabilityStartTime" => {
                availability_start_time = Some(record_unescaped_str(
                    c,
                    Mpd::F.availability_start_time,
                    attr.value,
                )?);
            }
            "publishTime" => {
                publish_time = Some(record_unescaped_str(c, Mpd::F.publish_time, attr.value)?);
            }
            "minimumUpdatePeriod" => {
                minimum_update_period =
                    Some(c.scope_str(Mpd::F.minimum_update_period, attr.value, |sc| {
                        IsoDuration::decode_from_cursor(sc, attr.value)
                    })?);
            }
            "timeShiftBufferDepth" => {
                time_shift_buffer_depth = Some(c.scope_str(
                    Mpd::F.time_shift_buffer_depth,
                    attr.value,
                    |sc| IsoDuration::decode_from_cursor(sc, attr.value),
                )?);
            }
            "suggestedPresentationDelay" => {
                suggested_presentation_delay = Some(c.scope_str(
                    Mpd::F.suggested_presentation_delay,
                    attr.value,
                    |sc| IsoDuration::decode_from_cursor(sc, attr.value),
                )?);
            }
            _ => {
                c.record_str_indexed(Mpd::F.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    let mut base_url = None;
    let mut service_descriptions = Vec::new();
    let mut utc_timings = Vec::new();
    let mut periods = Vec::new();
    let mut sd_idx = 0u32;
    let mut utc_idx = 0u32;
    let mut period_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    if !root_tag.self_closing {
        while let Some(child) = xml.next_child(c, Mpd::F.unknown_element)? {
            match child.local_name() {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, Mpd::F.base_url)?);
                }
                "ServiceDescription" => {
                    let sd = xml.element(
                        c,
                        Mpd::F.service_description,
                        Some(sd_idx),
                        child,
                        decode_service_description_cursor,
                    )?;
                    sd_idx += 1;
                    service_descriptions.push(sd);
                }
                "UTCTiming" => {
                    let utc = xml.element(
                        c,
                        Mpd::F.utc_timing,
                        Some(utc_idx),
                        child,
                        decode_utc_timing_cursor,
                    )?;
                    utc_idx += 1;
                    utc_timings.push(utc);
                }
                "Period" => {
                    let period = xml.element(
                        c,
                        Mpd::F.period,
                        Some(period_idx),
                        child,
                        decode_period_cursor,
                    )?;
                    period_idx += 1;
                    periods.push(period);
                }
                _ => {
                    let child_span = xml.skip(c, &child, Mpd::F.unknown_element)?;
                    c.record_str_indexed(Mpd::F.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    if xml.next_child(c, Mpd::F.unknown_element)?.is_some() {
        return Err(DashFormatError::InvalidXml(
            "unexpected element after </MPD>".into(),
        ));
    }

    Ok(Mpd {
        mpd_type: mpd_type.unwrap_or(MpdType::Static),
        profiles: profiles.ok_or(DashFormatError::MissingAttribute {
            element: "MPD",
            name: "profiles",
        })?,
        min_buffer_time: min_buffer_time.ok_or(DashFormatError::MissingAttribute {
            element: "MPD",
            name: "minBufferTime",
        })?,
        media_presentation_duration,
        availability_start_time,
        publish_time,
        minimum_update_period,
        time_shift_buffer_depth,
        suggested_presentation_delay,
        base_url,
        service_descriptions,
        utc_timings,
        periods,
    })
}

fn decode_service_description_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<ServiceDescription> {
    let f = &ServiceDescription::F;
    let mut id = None;
    let mut latency = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(record_unescaped_str(c, f.id, attr.value)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            if child.local_name() == "Latency" {
                latency = Some(xml.element(c, f.latency, None, child, decode_latency_cursor)?);
            } else {
                let child_span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(ServiceDescription { id, latency })
}

fn decode_latency_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Latency> {
    let f = &Latency::F;
    let mut lat = Latency::default();
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "target" => {
                lat.target_ms = Some(parse_u64_cursor(c, f.target_ms, attr.value, "target")?)
            }
            "min" => lat.min_ms = Some(parse_u64_cursor(c, f.min_ms, attr.value, "min")?),
            "max" => lat.max_ms = Some(parse_u64_cursor(c, f.max_ms, attr.value, "max")?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    xml.skip(c, &tag, ServiceDescription::F.unknown_element)?;
    Ok(lat)
}

fn decode_utc_timing_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<UtcTiming> {
    let f = &UtcTiming::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_unescaped_str(c, f.scheme_id_uri, attr.value)?);
            }
            "value" => value = Some(record_unescaped_str(c, f.value, attr.value)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    xml.skip(c, &tag, Mpd::F.unknown_element)?;
    Ok(UtcTiming {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "UTCTiming",
            name: "schemeIdUri",
        })?,
        value,
    })
}

fn decode_period_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Period> {
    let f = &Period::F;
    let mut id = None;
    let mut start = None;
    let mut duration = None;
    let mut base_url = None;
    let mut adaptation_sets = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut aset_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(record_unescaped_str(c, f.id, attr.value)?),
            "start" => {
                start = Some(c.scope_str(f.start, attr.value, |sc| {
                    IsoDuration::decode_from_cursor(sc, attr.value)
                })?);
            }
            "duration" => {
                duration = Some(c.scope_str(f.duration, attr.value, |sc| {
                    IsoDuration::decode_from_cursor(sc, attr.value)
                })?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            match child.local_name() {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                "AdaptationSet" => {
                    let aset = xml.element(
                        c,
                        f.adaptation_sets,
                        Some(aset_idx),
                        child,
                        decode_adaptation_set_cursor,
                    )?;
                    aset_idx += 1;
                    adaptation_sets.push(aset);
                }
                _ => {
                    let child_span = xml.skip(c, &child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(Period {
        id,
        start,
        duration,
        base_url,
        adaptation_sets,
    })
}

fn decode_adaptation_set_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<AdaptationSet> {
    let f = &AdaptationSet::F;
    let mut id = None;
    let mut content_type = None;
    let mut mime_type = None;
    let mut codecs = None;
    let mut segment_alignment = None;
    let mut start_with_sap = None;
    let mut lang = None;
    let mut base_url = None;
    let mut segment_template = None;
    let mut representations = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut rep_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(parse_u32_cursor(c, f.id, attr.value, "AdaptationSet id")?),
            "contentType" => {
                content_type = Some(c.try_map_str(f.content_type, attr.value, |s| {
                    Ok::<_, DashFormatError>(ContentType::parse(&unescape(s)?))
                })?);
            }
            "mimeType" => mime_type = Some(record_unescaped_str(c, f.mime_type, attr.value)?),
            "codecs" => codecs = Some(record_unescaped_str(c, f.codecs, attr.value)?),
            "segmentAlignment" => {
                segment_alignment = Some(parse_bool_cursor(
                    c,
                    f.segment_alignment,
                    attr.value,
                    "segmentAlignment",
                )?);
            }
            "startWithSAP" => {
                start_with_sap = Some(parse_u8_cursor(
                    c,
                    f.start_with_sap,
                    attr.value,
                    "startWithSAP",
                )?);
            }
            "lang" => lang = Some(record_unescaped_str(c, f.lang, attr.value)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            match child.local_name() {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                "SegmentTemplate" => {
                    segment_template = Some(xml.element(
                        c,
                        f.segment_template,
                        None,
                        child,
                        decode_segment_template_cursor,
                    )?);
                }
                "Representation" => {
                    let rep = xml.element(
                        c,
                        f.representations,
                        Some(rep_idx),
                        child,
                        decode_representation_cursor,
                    )?;
                    rep_idx += 1;
                    representations.push(rep);
                }
                _ => {
                    let child_span = xml.skip(c, &child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(AdaptationSet {
        id,
        content_type,
        mime_type,
        codecs,
        segment_alignment,
        start_with_sap,
        lang,
        base_url,
        segment_template,
        representations,
    })
}

fn decode_representation_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Representation> {
    let f = &Representation::F;
    let mut id = None;
    let mut bandwidth = None;
    let mut codecs = None;
    let mut mime_type = None;
    let mut width = None;
    let mut height = None;
    let mut frame_rate = None;
    let mut audio_sampling_rate = None;
    let mut base_url = None;
    let mut segment_template = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(record_unescaped_str(c, f.id, attr.value)?),
            "bandwidth" => {
                bandwidth = Some(parse_u64_cursor(c, f.bandwidth, attr.value, "bandwidth")?);
            }
            "codecs" => codecs = Some(record_unescaped_str(c, f.codecs, attr.value)?),
            "mimeType" => mime_type = Some(record_unescaped_str(c, f.mime_type, attr.value)?),
            "width" => width = Some(parse_u32_cursor(c, f.width, attr.value, "width")?),
            "height" => height = Some(parse_u32_cursor(c, f.height, attr.value, "height")?),
            "frameRate" => frame_rate = Some(record_unescaped_str(c, f.frame_rate, attr.value)?),
            "audioSamplingRate" => {
                audio_sampling_rate = Some(parse_audio_sampling_rate_cursor(
                    c,
                    f.audio_sampling_rate,
                    attr.value,
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            match child.local_name() {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                "SegmentTemplate" => {
                    segment_template = Some(xml.element(
                        c,
                        f.segment_template,
                        None,
                        child,
                        decode_segment_template_cursor,
                    )?);
                }
                _ => {
                    let child_span = xml.skip(c, &child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(Representation {
        id: id.ok_or(DashFormatError::MissingAttribute {
            element: "Representation",
            name: "id",
        })?,
        bandwidth: bandwidth.ok_or(DashFormatError::MissingAttribute {
            element: "Representation",
            name: "bandwidth",
        })?,
        codecs,
        mime_type,
        width,
        height,
        frame_rate,
        audio_sampling_rate,
        base_url,
        segment_template,
    })
}

fn decode_segment_template_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<SegmentTemplate> {
    let f = &SegmentTemplate::F;
    let mut timescale = 1u64;
    let mut duration = None;
    let mut start_number = 1u64;
    let mut initialization = None;
    let mut media = None;
    let mut presentation_time_offset = None;
    let mut availability_time_offset = None;
    let mut availability_time_complete = None;
    let mut timeline = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut s_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "timescale" => {
                timescale = c.try_map_uint_str(f.timescale, attr.value, |s| {
                    let v = s
                        .parse::<u64>()
                        .map_err(|e| DashFormatError::InvalidNumber {
                            context: "timescale",
                            detail: e.to_string(),
                        })?;
                    if v == 0 {
                        return Err(DashFormatError::InvalidNumber {
                            context: "timescale",
                            detail: "SegmentTemplate timescale must be > 0".to_owned(),
                        });
                    }
                    Ok((v, v))
                })?;
            }
            "duration" => duration = Some(parse_u64_cursor(c, f.duration, attr.value, "duration")?),
            "startNumber" => {
                start_number = parse_u64_cursor(c, f.start_number, attr.value, "startNumber")?;
            }
            "initialization" => {
                initialization = Some(record_unescaped_str(c, f.initialization, attr.value)?);
            }
            "media" => media = Some(record_unescaped_str(c, f.media, attr.value)?),
            "presentationTimeOffset" => {
                presentation_time_offset = Some(parse_u64_cursor(
                    c,
                    f.presentation_time_offset,
                    attr.value,
                    "presentationTimeOffset",
                )?);
            }
            "availabilityTimeOffset" => {
                availability_time_offset = Some(parse_f64_cursor(
                    c,
                    f.availability_time_offset,
                    attr.value,
                    "availabilityTimeOffset",
                )?);
            }
            "availabilityTimeComplete" => {
                availability_time_complete = Some(parse_bool_cursor(
                    c,
                    f.availability_time_complete,
                    attr.value,
                    "availabilityTimeComplete",
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            if child.local_name() == "SegmentTimeline" {
                if !child.self_closing {
                    while let Some(s_tag) = xml.next_child(c, f.unknown_element)? {
                        if s_tag.local_name() == "S" {
                            let entry = xml.element(
                                c,
                                f.timeline_entry,
                                Some(s_idx),
                                s_tag,
                                decode_timeline_entry_cursor,
                            )?;
                            s_idx += 1;
                            timeline.push(entry);
                        } else {
                            let s_span = xml.skip(c, &s_tag, f.unknown_element)?;
                            c.record_str_indexed(f.unknown_element, unknown_elem_idx, s_span);
                            unknown_elem_idx += 1;
                        }
                    }
                }
            } else {
                let child_span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(SegmentTemplate {
        timescale,
        duration,
        start_number,
        initialization,
        media,
        presentation_time_offset,
        availability_time_offset,
        availability_time_complete,
        timeline,
    })
}

fn decode_timeline_entry_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<SegmentTimelineEntry> {
    let f = &SegmentTimelineEntry::F;
    let mut t = None;
    let mut d = None;
    let mut r = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "t" => t = Some(parse_u64_cursor(c, f.t, attr.value, "S@t")?),
            "d" => d = Some(parse_u64_cursor(c, f.d, attr.value, "S@d")?),
            "r" => {
                r = Some(
                    c.parse_int_str(f.r, attr.value, |e: std::num::ParseIntError| {
                        DashFormatError::InvalidNumber {
                            context: "S@r",
                            detail: e.to_string(),
                        }
                    })?,
                );
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    xml.skip(c, &tag, SegmentTemplate::F.unknown_element)?;
    Ok(SegmentTimelineEntry {
        t,
        d: d.ok_or(DashFormatError::MissingAttribute {
            element: "S",
            name: "d",
        })?,
        r,
    })
}

struct TextLabel(String);
impl InspectLabel for TextLabel {}

fn read_base_url_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    child: StartTag<'a>,
    field: FieldSpec,
) -> DashFormatResult<String> {
    if child.self_closing {
        let TextLabel(s) = c.try_map_str(field, child.full_tag_slice, |_| {
            Ok::<_, DashFormatError>(TextLabel(String::new()))
        })?;
        Ok(s)
    } else {
        let (raw_span, decoded) = xml.text(c, field)?;
        let span = if raw_span.is_empty() {
            child.full_tag_slice
        } else {
            raw_span
        };
        let TextLabel(s) = c.try_map_str(field, span, |_| {
            Ok::<_, DashFormatError>(TextLabel(decoded))
        })?;
        Ok(s)
    }
}

fn record_unescaped_str<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> DashFormatResult<String> {
    let TextLabel(s) = c.try_map_str(field, raw, |slice| {
        Ok::<_, DashFormatError>(TextLabel(unescape(slice)?.into_owned()))
    })?;
    Ok(s)
}

fn parse_audio_sampling_rate_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> DashFormatResult<u32> {
    c.try_map_uint_str(field, raw, |s| {
        let unescaped = unescape(s)?;
        let tokens: Vec<&str> = unescaped.split_ascii_whitespace().collect();
        if tokens.is_empty() || tokens.len() > 2 {
            return Err(DashFormatError::InvalidNumber {
                context: "audioSamplingRate",
                detail: format!("expected 1 or 2 positive sample rates, got `{s}`"),
            });
        }
        let mut max_rate = 0u32;
        for tok in tokens {
            let rate = tok
                .parse::<u32>()
                .map_err(|e| DashFormatError::InvalidNumber {
                    context: "audioSamplingRate",
                    detail: e.to_string(),
                })?;
            if rate == 0 {
                return Err(DashFormatError::InvalidNumber {
                    context: "audioSamplingRate",
                    detail: "audioSamplingRate must be > 0".to_owned(),
                });
            }
            max_rate = max_rate.max(rate);
        }
        Ok((u64::from(max_rate), max_rate))
    })
}

fn parse_u8_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<u8> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        DashFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_u32_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<u32> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        DashFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_u64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<u64> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        DashFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_f64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<f64> {
    c.try_map_float_str(field, raw, |s| {
        let val = s
            .parse::<f64>()
            .map_err(|e| DashFormatError::InvalidNumber {
                context,
                detail: e.to_string(),
            })?;
        if !val.is_finite() || val < 0.0 {
            return Err(DashFormatError::InvalidNumber {
                context,
                detail: format!("non-finite or negative float `{s}`"),
            });
        }
        Ok((val, val))
    })
}

fn parse_bool_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    name: &str,
) -> DashFormatResult<bool> {
    c.try_map_str(field, raw, |s| match s.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(DashFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("expected boolean `true`/`false`, got `{other}`"),
        }),
    })
}
