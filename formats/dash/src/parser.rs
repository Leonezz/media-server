//! Single-source ISO/IEC 23009-1 MPEG-DASH MPD XML cursor parser backed by `wire_codec::TextCursor`.

use std::collections::BTreeSet;

use wire_codec::{
    FieldSpec, InspectLabel, ScopeTarget, TextCursor, TextInspect,
    xml::{Attribute, StartTag, XmlReader},
};

use crate::{
    errors::{DashFormatError, DashFormatResult, NumberError},
    mpd::Mpd,
    types::{
        AdaptationSet, AudioChannelConfiguration, AudioSamplingRate, ContentType, IsoDuration,
        Latency, MpdType, Period, Representation, SegmentTemplate, SegmentTimelineEntry,
        ServiceDescription, UtcTiming, register_service_id,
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
        let byte_offset = c.byte_offset_of(root_tag.name);
        c.try_map_str::<(), _, _>(Mpd::F.mpd_type, root_tag.name, |_| {
            Err(DashFormatError::UnexpectedTag {
                expected: "MPD",
                byte_offset,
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
                mpd_type = Some(
                    c.try_map_str(Mpd::F.mpd_type, attr.raw, |_| MpdType::parse(&attr.value))
                        .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?,
                )
            }
            "profiles" => {
                profiles = Some(record_non_empty_attribute(
                    c,
                    Mpd::F.profiles,
                    attr,
                    "MPD@profiles",
                )?);
            }
            "minBufferTime" => {
                min_buffer_time = Some(parse_duration_cursor(c, Mpd::F.min_buffer_time, attr)?);
            }
            "mediaPresentationDuration" => {
                media_presentation_duration = Some(parse_duration_cursor(
                    c,
                    Mpd::F.media_presentation_duration,
                    attr,
                )?);
            }
            "availabilityStartTime" => {
                availability_start_time =
                    Some(record_attribute(c, Mpd::F.availability_start_time, attr)?);
            }
            "publishTime" => {
                publish_time = Some(record_attribute(c, Mpd::F.publish_time, attr)?);
            }
            "minimumUpdatePeriod" => {
                minimum_update_period = Some(parse_duration_cursor(
                    c,
                    Mpd::F.minimum_update_period,
                    attr,
                )?);
            }
            "timeShiftBufferDepth" => {
                time_shift_buffer_depth = Some(parse_duration_cursor(
                    c,
                    Mpd::F.time_shift_buffer_depth,
                    attr,
                )?);
            }
            "suggestedPresentationDelay" => {
                suggested_presentation_delay = Some(parse_duration_cursor(
                    c,
                    Mpd::F.suggested_presentation_delay,
                    attr,
                )?);
            }
            _ => {
                c.record_str_indexed(Mpd::F.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }

    let mut base_url = None;
    let mut service_descriptions = Vec::new();
    let mut service_ids = BTreeSet::new();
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
                        |c, xml, tag| {
                            decode_service_description_cursor(c, xml, tag, &mut service_ids)
                        },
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

    xml.finish(c, Mpd::F.unknown_element)?;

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
    service_ids: &mut BTreeSet<u32>,
) -> DashFormatResult<ServiceDescription> {
    let f = &ServiceDescription::F;
    let mut id = None;
    let mut latencies = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => {
                id = Some(
                    c.try_map_uint_str(f.id, attr.raw, |_| {
                        let value = attr
                            .value
                            .parse::<u32>()
                            .map_err(|e| DashFormatError::number("ServiceDescription@id", e))?;
                        register_service_id(service_ids, value)?;
                        Ok::<_, DashFormatError>((u64::from(value), value))
                    })
                    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?,
                );
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }

    let id = id.ok_or(DashFormatError::MissingAttribute {
        element: "ServiceDescription",
        name: "id",
    })?;
    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            if child.local_name() == "Latency" {
                let index = latencies.len() as u32;
                latencies.push(xml.element(
                    c,
                    f.latencies,
                    Some(index),
                    child,
                    decode_latency_cursor,
                )?);
            } else {
                let child_span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(ServiceDescription { id, latencies })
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
            "referenceId" => {
                lat.reference_id = Some(parse_uint_cursor(
                    c,
                    f.reference_id,
                    attr,
                    "Latency@referenceId",
                )?);
            }
            "target" => {
                lat.target_ms = Some(parse_unsigned_int_cursor(c, f.target_ms, attr, "target")?)
            }
            "min" => lat.min_ms = Some(parse_unsigned_int_cursor(c, f.min_ms, attr, "min")?),
            "max" => lat.max_ms = Some(parse_unsigned_int_cursor(c, f.max_ms, attr, "max")?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        let mut index = 0;
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            let span = xml.skip(c, &child, f.unknown_element)?;
            c.record_str_indexed(f.unknown_element, index, span);
            index += 1;
        }
    }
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
                scheme_id_uri = Some(record_non_empty_attribute(
                    c,
                    f.scheme_id_uri,
                    attr,
                    "UTCTiming@schemeIdUri",
                )?);
            }
            "value" => value = Some(record_attribute(c, f.value, attr)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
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
    let mut segment_template = None;
    let mut adaptation_sets = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut aset_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(record_attribute(c, f.id, attr)?),
            "start" => {
                start = Some(parse_duration_cursor(c, f.start, attr)?);
            }
            "duration" => {
                duration = Some(parse_duration_cursor(c, f.duration, attr)?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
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

    let period = Period {
        id,
        start,
        duration,
        base_url,
        segment_template,
        adaptation_sets,
    };
    period.validate_template_timing()?;
    Ok(period)
}

fn decode_audio_channel_configuration<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<AudioChannelConfiguration> {
    let f = &AudioChannelConfiguration::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut id = None;
    let mut unknown = 0;
    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_non_empty_attribute(
                    c,
                    f.scheme_id_uri,
                    attr,
                    "AudioChannelConfiguration@schemeIdUri",
                )?);
            }
            "value" => value = Some(record_attribute(c, f.value, attr)?),
            "id" => id = Some(record_attribute(c, f.id, attr)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown, attr.raw);
                unknown += 1;
            }
        }
    }
    if !tag.self_closing {
        let mut index = 0;
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            let span = xml.skip(c, &child, f.unknown_element)?;
            c.record_str_indexed(f.unknown_element, index, span);
            index += 1;
        }
    }
    Ok(AudioChannelConfiguration {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "AudioChannelConfiguration",
            name: "schemeIdUri",
        })?,
        value,
        id,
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
    let mut frame_rate = None;
    let mut audio_sampling_rate = None;
    let mut audio_channel_configurations = Vec::new();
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
            "id" => id = Some(parse_uint_cursor(c, f.id, attr, "AdaptationSet@id")?),
            "contentType" => {
                content_type = Some(c.try_map_str(f.content_type, attr.raw, |_| {
                    Ok::<_, DashFormatError>(ContentType::parse(&attr.value))
                })?);
            }
            "mimeType" => mime_type = Some(record_attribute(c, f.mime_type, attr)?),
            "codecs" => codecs = Some(record_attribute(c, f.codecs, attr)?),
            "frameRate" => frame_rate = Some(record_attribute(c, f.frame_rate, attr)?),
            "audioSamplingRate" => {
                audio_sampling_rate = Some(parse_audio_sampling_rate_cursor(
                    c,
                    f.audio_sampling_rate,
                    attr,
                )?);
            }
            "segmentAlignment" => {
                segment_alignment = Some(parse_bool_cursor(
                    c,
                    f.segment_alignment,
                    attr,
                    "segmentAlignment",
                )?);
            }
            "startWithSAP" => {
                start_with_sap = Some(
                    c.try_map_uint_str(f.start_with_sap, attr.raw, |_| {
                        let value = attr
                            .value
                            .parse::<u8>()
                            .map_err(|e| DashFormatError::number("startWithSAP", e))?;
                        crate::types::validate_start_with_sap(value)?;
                        Ok::<_, DashFormatError>((u64::from(value), value))
                    })
                    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?,
                );
            }
            "lang" => lang = Some(record_attribute(c, f.lang, attr)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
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
                "AudioChannelConfiguration" => {
                    audio_channel_configurations.push(xml.element(
                        c,
                        f.audio_channel_configurations,
                        Some(audio_channel_configurations.len() as u32),
                        child,
                        decode_audio_channel_configuration,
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
        frame_rate,
        audio_sampling_rate,
        audio_channel_configurations,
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
    let mut audio_channel_configurations = Vec::new();
    let mut base_url = None;
    let mut segment_template = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => {
                let TextLabel(value) = c
                    .try_map_str(f.id, attr.raw, |_| {
                        crate::types::validate_representation_id(&attr.value)?;
                        Ok::<_, DashFormatError>(TextLabel(attr.value.to_string()))
                    })
                    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?;
                id = Some(value);
            }
            "bandwidth" => {
                bandwidth = Some(parse_unsigned_int_cursor(
                    c,
                    f.bandwidth,
                    attr,
                    "bandwidth",
                )?);
            }
            "codecs" => codecs = Some(record_attribute(c, f.codecs, attr)?),
            "mimeType" => mime_type = Some(record_attribute(c, f.mime_type, attr)?),
            "width" => width = Some(parse_uint_cursor(c, f.width, attr, "width")?),
            "height" => height = Some(parse_uint_cursor(c, f.height, attr, "height")?),
            "frameRate" => frame_rate = Some(record_attribute(c, f.frame_rate, attr)?),
            "audioSamplingRate" => {
                audio_sampling_rate = Some(parse_audio_sampling_rate_cursor(
                    c,
                    f.audio_sampling_rate,
                    attr,
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            match child.local_name() {
                "AudioChannelConfiguration" => {
                    audio_channel_configurations.push(xml.element(
                        c,
                        f.audio_channel_configurations,
                        Some(audio_channel_configurations.len() as u32),
                        child,
                        decode_audio_channel_configuration,
                    )?);
                }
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
        audio_channel_configurations,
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
    let mut has_timescale = false;
    let mut duration = None;
    let mut start_number = 1u64;
    let mut has_start_number = false;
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
                timescale = c
                    .try_map_uint_str(f.timescale, attr.raw, |_| {
                        let v = attr
                            .value
                            .parse::<u32>()
                            .map(u64::from)
                            .map_err(|e| DashFormatError::number("timescale", e))?;
                        if v == 0 {
                            return Err(DashFormatError::number(
                                "timescale",
                                NumberError::Positive,
                            ));
                        }
                        Ok((v, v))
                    })
                    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?;
                has_timescale = true;
            }
            "duration" => {
                duration = Some(parse_unsigned_int_cursor(c, f.duration, attr, "duration")?)
            }
            "endNumber" => {
                check_timing_extension(
                    c,
                    f.end_number,
                    attr,
                    "SegmentTemplate@endNumber",
                    None::<u64>,
                )?;
            }
            "startNumber" => {
                start_number = parse_uint_cursor(c, f.start_number, attr, "startNumber")?;
                has_start_number = true;
            }
            "initialization" => {
                initialization = Some(record_attribute(c, f.initialization, attr)?);
            }
            "media" => media = Some(record_attribute(c, f.media, attr)?),
            "presentationTimeOffset" => {
                presentation_time_offset = Some(parse_uint_cursor(
                    c,
                    f.presentation_time_offset,
                    attr,
                    "presentationTimeOffset",
                )?);
            }
            "availabilityTimeOffset" => {
                availability_time_offset = Some(parse_f64_cursor(
                    c,
                    f.availability_time_offset,
                    attr,
                    "availabilityTimeOffset",
                )?);
            }
            "availabilityTimeComplete" => {
                availability_time_complete = Some(parse_bool_cursor(
                    c,
                    f.availability_time_complete,
                    attr,
                    "availabilityTimeComplete",
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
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
        has_timescale,
        duration,
        start_number,
        has_start_number,
        initialization,
        media,
        presentation_time_offset,
        availability_time_offset,
        availability_time_complete,
        timeline,
    })
}

// Timing extensions must not silently turn into sequential, fixed-duration
// requests. Only the default sequence size is equivalent to a single segment.
fn check_timing_extension<'a, C, N>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    name: &'static str,
    supported: Option<N>,
) -> DashFormatResult<()>
where
    C: TextCursor<'a>,
    N: Copy
        + Into<u64>
        + InspectLabel
        + PartialEq
        + std::str::FromStr<Err = std::num::ParseIntError>,
{
    c.try_map_uint_str(field, attr.raw, |_| {
        let value = attr
            .value
            .parse::<N>()
            .map_err(|e| DashFormatError::number(name, e))?;
        if Some(value) != supported {
            return Err(DashFormatError::UnsupportedTimelineAttribute {
                name,
                byte_offset: None,
            });
        }
        Ok((value.into(), value))
    })
    .map(|_| ())
    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))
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
            "t" => t = Some(parse_uint_cursor(c, f.t, attr, "S@t")?),
            "d" => d = Some(parse_uint_cursor(c, f.d, attr, "S@d")?),
            "p" => check_timing_extension(c, f.p, attr, "S@p", None::<u32>)?,
            "pE" => check_timing_extension(c, f.p_e, attr, "S@pE", None::<u32>)?,
            "ssp" => check_timing_extension(c, f.ssp, attr, "S@ssp", None::<u32>)?,
            "k" => check_timing_extension(c, f.k, attr, "S@k", Some(1u32))?,
            "n" => check_timing_extension(c, f.n, attr, "S@n", None::<u64>)?,
            "r" => {
                r = Some(
                    c.try_map_int_str(f.r, attr.raw, |_| {
                        let value = attr
                            .value
                            .parse::<i64>()
                            .map_err(|e| DashFormatError::number("S@r", e))?;
                        Ok::<_, DashFormatError>((value, value))
                    })
                    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?,
                );
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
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

fn parse_duration_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: impl ScopeTarget,
    attr: &Attribute<'a>,
) -> DashFormatResult<IsoDuration> {
    c.scope_str(field, attr.raw, |sc| {
        IsoDuration::decode_from_cursor(sc, attr.raw, &attr.value)
    })
}

fn record_attribute<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
) -> DashFormatResult<String> {
    let TextLabel(s) = c.try_map_str(field, attr.raw, |_| {
        Ok::<_, DashFormatError>(TextLabel(attr.value.to_string()))
    })?;
    Ok(s)
}

fn record_non_empty_attribute<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    name: &'static str,
) -> DashFormatResult<String> {
    let TextLabel(s) = c
        .try_map_str(field, attr.raw, |_| {
            if attr.value.trim().is_empty() {
                return Err(DashFormatError::InvalidAttribute {
                    name,
                    detail: "attribute must not be empty",
                    byte_offset: None,
                });
            }
            Ok::<_, DashFormatError>(TextLabel(attr.value.to_string()))
        })
        .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))?;
    Ok(s)
}

fn parse_audio_sampling_rate_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
) -> DashFormatResult<AudioSamplingRate> {
    let mut tokens = attr.value.split_ascii_whitespace();
    let first = tokens.next();
    let second = tokens.next();
    let invalid_count = || DashFormatError::number("audioSamplingRate", NumberError::RateCount);
    let parse_rate = |token: &str| {
        token
            .parse::<u32>()
            .map_err(|e| DashFormatError::number("audioSamplingRate", e))
    };
    if let Some(second) = second {
        // A pair is one XML attribute. Preserve its entire lexical span, including entities.
        c.try_map_str(field, attr.raw, |_| {
            if tokens.next().is_some() {
                return Err(invalid_count());
            }
            AudioSamplingRate::Range {
                min: parse_rate(first.ok_or_else(invalid_count)?)?,
                max: parse_rate(second)?,
            }
            .validate()
        })
    } else {
        c.try_map_uint_str(field, attr.raw, |_| {
            let rate = parse_rate(first.ok_or_else(invalid_count)?)?;
            Ok((u64::from(rate), AudioSamplingRate::Single(rate).validate()?))
        })
    }
    .map_err(|e: DashFormatError| e.at_byte(c.byte_offset_of(attr.raw)))
}

// Keep the arithmetic domain wide while respecting xs:unsignedInt on the wire.
fn parse_unsigned_int_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    context: &'static str,
) -> DashFormatResult<u64> {
    parse_uint_cursor::<_, u32>(c, field, attr, context).map(u64::from)
}

fn parse_uint_cursor<'a, C, N>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    context: &'static str,
) -> DashFormatResult<N>
where
    C: TextCursor<'a>,
    N: Copy + Into<u64> + InspectLabel + std::str::FromStr<Err = std::num::ParseIntError>,
{
    c.try_map_uint_str(field, attr.raw, |_| {
        let value = attr
            .value
            .parse::<N>()
            .map_err(|e| DashFormatError::number(context, e))?;
        Ok::<_, DashFormatError>((value.into(), value))
    })
    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))
}

fn parse_f64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    context: &'static str,
) -> DashFormatResult<f64> {
    c.try_map_float_str(field, attr.raw, |_| {
        let val = attr
            .value
            .parse::<f64>()
            .map_err(|e| DashFormatError::number(context, e))?;
        if !val.is_finite() || val < 0.0 {
            return Err(DashFormatError::number(context, NumberError::NonNegative));
        }
        Ok((val, val))
    })
    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))
}

fn parse_bool_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    name: &'static str,
) -> DashFormatResult<bool> {
    c.try_map_str(field, attr.raw, |_| match attr.value.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(DashFormatError::InvalidAttribute {
            name,
            detail: "expected true or false",
            byte_offset: None,
        }),
    })
    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))
}
