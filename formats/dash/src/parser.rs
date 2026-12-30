//! Single-source ISO/IEC 23009-1 MPEG-DASH MPD XML cursor parser backed by `wire_codec::TextCursor`.

use std::{borrow::Cow, collections::BTreeSet};

use wire_codec::{
    FieldSpec, InspectLabel, ScopeTarget, TextCursor, TextInspect,
    xml::{Attribute, StartTag, XmlReader},
};

use crate::{
    errors::{DashFormatError, DashFormatResult, NumberError},
    mpd::{MPD_NAMESPACE, Mpd},
    types::{
        AdaptationSet, AudioChannelConfiguration, AudioSamplingRate, ContentProtection,
        ContentType, DashByteRange, DashEvent, EventStream, InbandEventStream, IsoDuration,
        Latency, MpdType, PatternScope, Period, Representation, Role, SegmentBase,
        SegmentInitialization, SegmentTemplate, SegmentTimelineEntry, ServiceDescription,
        ServiceScope, UtcTiming, register_service_id,
    },
};

/// Maximum allowed total XML element nesting depth across known MPD elements and skipped extensions.
pub const MAX_XML_DEPTH: usize = 64;

// Accept the namespace-free documents used by existing clients. An explicitly
// bound extension never inherits DASH semantics through its local name.
fn dash_name<'a>(xml: &XmlReader<'_>, tag: &StartTag<'a>) -> DashFormatResult<Option<&'a str>> {
    Ok(match xml.element_namespace(tag)?.as_deref() {
        None | Some(MPD_NAMESPACE) => Some(tag.local_name()),
        Some(_) => None,
    })
}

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
    if dash_name(xml, &root_tag)? != Some("MPD") {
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
                    c.try_map_token(Mpd::F.mpd_type, attr.raw, &attr.value, MpdType::parse)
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
            match dash_name(xml, &child)? {
                Some("BaseURL") => {
                    base_url = Some(read_base_url_cursor(c, xml, child, Mpd::F.base_url)?);
                }
                Some("ServiceDescription") => {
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
                Some("UTCTiming") => {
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
                Some("Period") => {
                    let period =
                        xml.element(c, Mpd::F.period, Some(period_idx), child, |c, xml, tag| {
                            decode_period_cursor(c, xml, tag, &mut service_ids)
                        })?;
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
    let mut scopes = Vec::new();
    let mut latencies = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => {
                id = Some(map_uint_cursor(
                    c,
                    f.id,
                    attr,
                    "ServiceDescription@id",
                    |value| {
                        register_service_id(service_ids, value)?;
                        Ok(value)
                    },
                )?);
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
            match dash_name(xml, &child)? {
                Some("Scope") => scopes.push(xml.element(
                    c,
                    f.scopes,
                    Some(scopes.len() as u32),
                    child,
                    decode_service_scope,
                )?),
                Some("Latency") => latencies.push(xml.element(
                    c,
                    f.latencies,
                    Some(latencies.len() as u32),
                    child,
                    decode_latency_cursor,
                )?),
                _ => {
                    let child_span = xml.skip(c, &child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(ServiceDescription {
        id,
        scopes,
        latencies,
    })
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
                scheme_id_uri = Some(record_scheme_id_uri(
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
    service_ids: &mut BTreeSet<u32>,
) -> DashFormatResult<Period> {
    let f = &Period::F;
    let mut id = None;
    let mut start = None;
    let mut duration = None;
    let mut base_url = None;
    let mut level = TemplateLevel::default();
    let mut segment_base = None;
    let mut service_descriptions = Vec::new();
    let mut event_streams = Vec::new();
    let mut adaptation_sets = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut es_idx = 0u32;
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
            match dash_name(xml, &child)? {
                Some("BaseURL") => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                Some("SegmentBase") => {
                    segment_base = Some(xml.element(
                        c,
                        f.segment_base,
                        None,
                        child,
                        decode_segment_base_cursor,
                    )?);
                }
                Some("SegmentTemplate") => level.read(c, xml, child, f.segment_template)?,
                Some("ServiceDescription") => service_descriptions.push(xml.element(
                    c,
                    f.service_descriptions,
                    Some(service_descriptions.len() as u32),
                    child,
                    |c, xml, tag| decode_service_description_cursor(c, xml, tag, service_ids),
                )?),
                Some("EventStream") => {
                    let es = xml.element(
                        c,
                        f.event_streams,
                        Some(es_idx),
                        child,
                        decode_event_stream_cursor,
                    )?;
                    es_idx += 1;
                    event_streams.push(es);
                }
                Some("AdaptationSet") => {
                    let aset = xml.element(
                        c,
                        f.adaptation_sets,
                        Some(aset_idx),
                        child,
                        |c, xml, tag| decode_adaptation_set_cursor(c, xml, tag, level.child()),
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
        segment_base,
        segment_template: level.template,
        service_descriptions,
        event_streams,
        adaptation_sets,
    };
    period.validate_template_timing().inspect_err(|error| {
        if let DashFormatError::InvalidAttribute {
            name,
            byte_offset: Some(offset),
            ..
        } = error
        {
            let field = match *name {
                "SegmentTemplate@duration" => SegmentTemplate::F.duration,
                "SegmentTemplate@endSubNumber" => SegmentTemplate::F.end_sub_number,
                _ => return,
            };
            c.inspect_with_tracer(|tracer| tracer.invalidate_field_at(field, *offset, error));
        }
    })?;
    Ok(period)
}

// Scope and AudioChannelConfiguration share the XML DescriptorType grammar.
// Use their own field handles so inspection keeps each element's semantics.
struct DescriptorFields {
    element: &'static str,
    scheme_attribute: &'static str,
    scheme_id_uri: FieldSpec,
    value: FieldSpec,
    id: FieldSpec,
    unknown_attribute: FieldSpec,
    unknown_element: FieldSpec,
}

fn decode_service_scope<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<ServiceScope> {
    let f = &ServiceScope::F;
    let (scheme_id_uri, value, id) = decode_descriptor(
        c,
        xml,
        tag,
        DescriptorFields {
            element: "Scope",
            scheme_attribute: "Scope@schemeIdUri",
            scheme_id_uri: f.scheme_id_uri,
            value: f.value,
            id: f.id,
            unknown_attribute: f.unknown_attribute,
            unknown_element: f.unknown_element,
        },
    )?;
    Ok(ServiceScope {
        scheme_id_uri,
        value,
        id,
    })
}

fn decode_audio_channel_configuration<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<AudioChannelConfiguration> {
    let f = &AudioChannelConfiguration::F;
    let (scheme_id_uri, value, id) = decode_descriptor(
        c,
        xml,
        tag,
        DescriptorFields {
            element: "AudioChannelConfiguration",
            scheme_attribute: "AudioChannelConfiguration@schemeIdUri",
            scheme_id_uri: f.scheme_id_uri,
            value: f.value,
            id: f.id,
            unknown_attribute: f.unknown_attribute,
            unknown_element: f.unknown_element,
        },
    )?;
    Ok(AudioChannelConfiguration {
        scheme_id_uri,
        value,
        id,
    })
}

fn decode_descriptor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    f: DescriptorFields,
) -> DashFormatResult<(String, Option<String>, Option<String>)> {
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut id = None;
    let mut unknown = 0;
    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_scheme_id_uri(
                    c,
                    f.scheme_id_uri,
                    attr,
                    f.scheme_attribute,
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
    Ok((
        scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: f.element,
            name: "schemeIdUri",
        })?,
        value,
        id,
    ))
}

fn decode_adaptation_set_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    mut level: TemplateLevel<'_>,
) -> DashFormatResult<AdaptationSet> {
    let f = &AdaptationSet::F;
    let mut id = None;
    let mut content_type = None;
    let mut mime_type = None;
    let mut codecs = None;
    let mut frame_rate = None;
    let mut audio_sampling_rate = None;
    let mut audio_channel_configurations = Vec::new();
    let mut content_protections = Vec::new();
    let mut roles = Vec::new();
    let mut inband_event_streams = Vec::new();
    let mut segment_alignment = None;
    let mut start_with_sap = None;
    let mut lang = None;
    let mut base_url = None;
    let mut segment_base = None;
    let mut representations = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut rep_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(parse_uint_cursor(c, f.id, attr, "AdaptationSet@id")?),
            "contentType" => {
                content_type = Some(c.try_map_token(
                    f.content_type,
                    attr.raw,
                    &attr.value,
                    |token| Ok::<_, DashFormatError>(ContentType::parse(token)),
                )?);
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
                start_with_sap = Some(map_uint_cursor(
                    c,
                    f.start_with_sap,
                    attr,
                    "startWithSAP",
                    |value| {
                        crate::types::validate_start_with_sap(value)?;
                        Ok(value)
                    },
                )?);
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
            match dash_name(xml, &child)? {
                Some("BaseURL") => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                Some("SegmentBase") => {
                    segment_base = Some(xml.element(
                        c,
                        f.segment_base,
                        None,
                        child,
                        decode_segment_base_cursor,
                    )?);
                }
                Some("SegmentTemplate") => level.read(c, xml, child, f.segment_template)?,
                Some("ContentProtection") => {
                    content_protections.push(xml.element(
                        c,
                        f.content_protections,
                        Some(content_protections.len() as u32),
                        child,
                        decode_content_protection_cursor,
                    )?);
                }
                Some("Role") => {
                    roles.push(xml.element(
                        c,
                        f.roles,
                        Some(roles.len() as u32),
                        child,
                        decode_role_cursor,
                    )?);
                }
                Some("InbandEventStream") => {
                    inband_event_streams.push(xml.element(
                        c,
                        f.inband_event_streams,
                        Some(inband_event_streams.len() as u32),
                        child,
                        decode_inband_event_stream_cursor,
                    )?);
                }
                Some("AudioChannelConfiguration") => {
                    audio_channel_configurations.push(xml.element(
                        c,
                        f.audio_channel_configurations,
                        Some(audio_channel_configurations.len() as u32),
                        child,
                        decode_audio_channel_configuration,
                    )?);
                }
                Some("Representation") => {
                    let rep =
                        xml.element(c, f.representations, Some(rep_idx), child, |c, xml, tag| {
                            decode_representation_cursor(c, xml, tag, level.child())
                        })?;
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
        content_protections,
        roles,
        inband_event_streams,
        segment_alignment,
        start_with_sap,
        lang,
        base_url,
        segment_base,
        segment_template: level.template,
        representations,
    })
}

fn decode_representation_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    mut level: TemplateLevel<'_>,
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
    let mut content_protections = Vec::new();
    let mut inband_event_streams = Vec::new();
    let mut base_url = None;
    let mut segment_base = None;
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
            match dash_name(xml, &child)? {
                Some("AudioChannelConfiguration") => {
                    audio_channel_configurations.push(xml.element(
                        c,
                        f.audio_channel_configurations,
                        Some(audio_channel_configurations.len() as u32),
                        child,
                        decode_audio_channel_configuration,
                    )?);
                }
                Some("ContentProtection") => {
                    content_protections.push(xml.element(
                        c,
                        f.content_protections,
                        Some(content_protections.len() as u32),
                        child,
                        decode_content_protection_cursor,
                    )?);
                }
                Some("InbandEventStream") => {
                    inband_event_streams.push(xml.element(
                        c,
                        f.inband_event_streams,
                        Some(inband_event_streams.len() as u32),
                        child,
                        decode_inband_event_stream_cursor,
                    )?);
                }
                Some("BaseURL") => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                Some("SegmentBase") => {
                    segment_base = Some(xml.element(
                        c,
                        f.segment_base,
                        None,
                        child,
                        decode_segment_base_cursor,
                    )?);
                }
                Some("SegmentTemplate") => level.read(c, xml, child, f.segment_template)?,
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
        content_protections,
        inband_event_streams,
        base_url,
        segment_base,
        segment_template: level.template,
    })
}

// The MPD schema puts the single SegmentTemplate before any lower levels.
// Once a child inherits this scope, later declarations would change the
// meaning of an S@p that was already checked.
#[derive(Default)]
struct TemplateLevel<'a> {
    template: Option<SegmentTemplate>,
    patterns: PatternScope<'a>,
    has_children: bool,
}

impl TemplateLevel<'_> {
    fn child(&mut self) -> TemplateLevel<'_> {
        self.has_children = true;
        TemplateLevel {
            patterns: self.patterns.child(),
            ..Default::default()
        }
    }

    fn read<'a, C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        xml: &mut XmlReader<'a>,
        tag: StartTag<'a>,
        field: FieldSpec,
    ) -> DashFormatResult<()> {
        if self.template.is_some() || self.has_children {
            let byte_offset = c.byte_offset_of(tag.name);
            return c.try_map_str(field, tag.name, |_| {
                Err(DashFormatError::InvalidAttribute {
                    name: "SegmentTemplate",
                    detail: "expected at most one SegmentTemplate before descendant levels",
                    byte_offset,
                })
            });
        }
        let template = xml.element(c, field, None, tag, |c, xml, tag| {
            decode_segment_template_cursor(c, xml, tag, &mut self.patterns)
        })?;
        self.template = Some(template);
        Ok(())
    }
}

fn decode_content_protection_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<ContentProtection> {
    let f = &ContentProtection::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut default_kid = None;
    let mut pssh = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_scheme_id_uri(
                    c,
                    f.scheme_id_uri,
                    attr,
                    "ContentProtection@schemeIdUri",
                )?);
            }
            "value" => value = Some(record_attribute(c, f.value, attr)?),
            "cenc:default_KID" => {
                default_kid = Some(record_non_empty_attribute(
                    c,
                    f.default_kid,
                    attr,
                    "ContentProtection@cenc:default_KID",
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
            if child.local_name() == "pssh" {
                let text = read_base_url_cursor(c, xml, child, f.pssh)?;
                pssh = Some(text);
            } else {
                let span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(ContentProtection {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "ContentProtection",
            name: "schemeIdUri",
        })?,
        value,
        default_kid,
        pssh,
    })
}

fn decode_role_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Role> {
    let f = &Role::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_scheme_id_uri(
                    c,
                    f.scheme_id_uri,
                    attr,
                    "Role@schemeIdUri",
                )?);
            }
            "value" => value = Some(record_attribute(c, f.value, attr)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }
    xml.skip(c, &tag, f.unknown_element)?;
    Ok(Role {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "Role",
            name: "schemeIdUri",
        })?,
        value,
    })
}

fn decode_inband_event_stream_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<InbandEventStream> {
    let f = &InbandEventStream::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_scheme_id_uri(
                    c,
                    f.scheme_id_uri,
                    attr,
                    "InbandEventStream@schemeIdUri",
                )?);
            }
            "value" => value = Some(record_attribute(c, f.value, attr)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }
    xml.skip(c, &tag, f.unknown_element)?;
    Ok(InbandEventStream {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "InbandEventStream",
            name: "schemeIdUri",
        })?,
        value,
    })
}

fn decode_event_stream_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<EventStream> {
    let f = &EventStream::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut timescale = None;
    let mut events = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_scheme_id_uri(
                    c,
                    f.scheme_id_uri,
                    attr,
                    "EventStream@schemeIdUri",
                )?);
            }
            "value" => value = Some(record_attribute(c, f.value, attr)?),
            "timescale" => {
                timescale = Some(parse_positive_uint_cursor::<u32>(
                    c,
                    f.timescale,
                    attr,
                    "EventStream@timescale",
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
            if dash_name(xml, &child)? == Some("Event") {
                events.push(xml.element(
                    c,
                    f.events,
                    Some(events.len() as u32),
                    child,
                    decode_event_cursor,
                )?);
            } else {
                let span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(EventStream {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "EventStream",
            name: "schemeIdUri",
        })?,
        value,
        timescale,
        events,
    })
}

fn decode_event_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<DashEvent> {
    let f = &DashEvent::F;
    let mut id = None;
    let mut presentation_time = None;
    let mut duration = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "id" => id = Some(record_attribute(c, f.id, attr)?),
            "presentationTime" => {
                presentation_time = Some(parse_uint_cursor(
                    c,
                    f.presentation_time,
                    attr,
                    "Event@presentationTime",
                )?);
            }
            "duration" => {
                duration = Some(parse_uint_cursor(c, f.duration, attr, "Event@duration")?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }

    let content = if tag.self_closing {
        None
    } else {
        let (raw_span, decoded) = xml.text(c, f.content)?;
        let span = if raw_span.is_empty() {
            tag.full_tag_slice
        } else {
            raw_span
        };
        if decoded.is_empty() {
            None
        } else {
            let TextLabel(s) = c.try_map_str(f.content, span, |_| {
                Ok::<_, DashFormatError>(TextLabel(decoded))
            })?;
            Some(s)
        }
    };

    Ok(DashEvent {
        id,
        presentation_time,
        duration,
        content,
    })
}

fn decode_segment_base_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<SegmentBase> {
    let f = &SegmentBase::F;
    let mut timescale = None;
    let mut presentation_time_offset = None;
    let mut index_range = None;
    let mut index_range_exact = None;
    let mut initialization = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "timescale" => {
                timescale = Some(parse_positive_uint_cursor::<u32>(
                    c,
                    f.timescale,
                    attr,
                    "SegmentBase@timescale",
                )?);
            }
            "presentationTimeOffset" => {
                presentation_time_offset = Some(parse_uint_cursor(
                    c,
                    f.presentation_time_offset,
                    attr,
                    "SegmentBase@presentationTimeOffset",
                )?);
            }
            "indexRange" => {
                index_range = Some(c.scope_str(f.index_range, attr.raw, |sc| {
                    DashByteRange::decode_from_cursor(sc, attr.raw)
                })?);
            }
            "indexRangeExact" => {
                index_range_exact = Some(parse_bool_cursor(
                    c,
                    f.index_range_exact,
                    attr,
                    "SegmentBase@indexRangeExact",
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
            if dash_name(xml, &child)? == Some("Initialization") {
                initialization = Some(xml.element(
                    c,
                    f.initialization,
                    None,
                    child,
                    decode_segment_initialization_cursor,
                )?);
            } else {
                let span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(SegmentBase {
        timescale,
        presentation_time_offset,
        index_range,
        index_range_exact,
        initialization,
    })
}

fn decode_segment_initialization_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<SegmentInitialization> {
    let f = &SegmentInitialization::F;
    let mut source_url = None;
    let mut range = None;
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "sourceURL" => source_url = Some(record_attribute(c, f.source_url, attr)?),
            "range" => {
                range = Some(c.scope_str(f.range, attr.raw, |sc| {
                    DashByteRange::decode_from_cursor(sc, attr.raw)
                })?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.raw);
                unknown_attr_idx += 1;
            }
        }
    }
    xml.skip(c, &tag, f.unknown_element)?;
    Ok(SegmentInitialization { source_url, range })
}

fn decode_segment_template_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    patterns: &mut PatternScope<'_>,
) -> DashFormatResult<SegmentTemplate> {
    let f = &SegmentTemplate::F;
    let mut template = SegmentTemplate::default();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "timescale" => {
                template.timescale =
                    parse_positive_uint_cursor::<u32>(c, f.timescale, attr, "timescale")?;
                template.has_timescale = true;
            }
            "duration" => {
                template.duration =
                    Some(parse_unsigned_int_cursor(c, f.duration, attr, "duration")?);
                template.offsets.duration = c.byte_offset_of(attr.raw);
            }
            "k" => {
                template.k = Some(parse_positive_uint_cursor::<u64>(
                    c,
                    f.k,
                    attr,
                    "SegmentTemplate@k",
                )?);
                template.offsets.k = c.byte_offset_of(attr.raw);
            }
            "endNumber" => {
                template.end_number = Some(parse_uint_cursor(
                    c,
                    f.end_number,
                    attr,
                    "SegmentTemplate@endNumber",
                )?);
                template.offsets.end_number = c.byte_offset_of(attr.raw);
            }
            "endSubNumber" => {
                template.end_sub_number = Some(parse_uint_cursor(
                    c,
                    f.end_sub_number,
                    attr,
                    "SegmentTemplate@endSubNumber",
                )?);
                template.offsets.end_sub_number = c.byte_offset_of(attr.raw);
            }
            "startNumber" => {
                template.start_number = parse_uint_cursor(c, f.start_number, attr, "startNumber")?;
                template.has_start_number = true;
            }
            "initialization" => {
                template.initialization = Some(record_attribute(c, f.initialization, attr)?);
            }
            "media" => template.media = Some(record_attribute(c, f.media, attr)?),
            "presentationTimeOffset" => {
                template.presentation_time_offset = Some(parse_uint_cursor(
                    c,
                    f.presentation_time_offset,
                    attr,
                    "presentationTimeOffset",
                )?);
            }
            "availabilityTimeOffset" => {
                template.availability_time_offset = Some(parse_f64_cursor(
                    c,
                    f.availability_time_offset,
                    attr,
                    "availabilityTimeOffset",
                )?);
            }
            "availabilityTimeComplete" => {
                template.availability_time_complete = Some(parse_bool_cursor(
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
            if dash_name(xml, &child)? == Some("SegmentTimeline") {
                decode_segment_timeline_cursor(
                    c,
                    xml,
                    child,
                    &mut template,
                    patterns,
                    &mut unknown_elem_idx,
                )?;
            } else {
                let child_span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(template)
}

fn decode_segment_timeline_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    template: &mut SegmentTemplate,
    patterns: &mut PatternScope<'_>,
    unknown: &mut u32,
) -> DashFormatResult<()> {
    let f = &SegmentTemplate::F;
    let offset = c.byte_offset_of(tag.name);
    let invalid = |detail| DashFormatError::InvalidAttribute {
        name: "SegmentTimeline",
        detail,
        byte_offset: offset,
    };
    if !template.timeline.is_empty() {
        let error = invalid("only one SegmentTimeline is allowed per template");
        return c.try_map_str(f.timeline, tag.name, |_| Err(error));
    }
    if !tag.self_closing {
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            match dash_name(xml, &child)? {
                Some("S") => {
                    let entry = xml.element(
                        c,
                        f.timeline_entry,
                        Some(template.timeline.len() as u32),
                        child,
                        |sc, xml, tag| {
                            decode_timeline_entry_cursor(
                                sc,
                                xml,
                                tag,
                                patterns,
                                &mut template.offsets.timeline,
                            )
                        },
                    )?;
                    template.timeline.push(entry);
                }
                Some("Pattern") => {
                    if !template.timeline.is_empty() {
                        let byte_offset = c.byte_offset_of(child.name);
                        return c.try_map_str(f.patterns, child.name, |_| {
                            Err(DashFormatError::InvalidAttribute {
                                name: "Pattern",
                                detail: "Pattern declarations must precede S entries",
                                byte_offset,
                            })
                        });
                    }
                    template.patterns.push(xml.element(
                        c,
                        f.patterns,
                        Some(template.patterns.len() as u32),
                        child,
                        |c, xml, tag| decode_pattern_cursor(c, xml, tag, patterns),
                    )?);
                }
                _ => {
                    let span = xml.skip(c, &child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, *unknown, span);
                    *unknown += 1;
                }
            }
        }
    }
    if template.timeline.is_empty() {
        return c.try_map_str(f.timeline, tag.name, |_| {
            Err(invalid("at least one S entry is required"))
        });
    }
    Ok(())
}

fn decode_timeline_entry_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    patterns: &PatternScope<'_>,
    first_extension: &mut Option<usize>,
) -> DashFormatResult<SegmentTimelineEntry> {
    let f = &SegmentTimelineEntry::F;
    let mut entry = SegmentTimelineEntry::default();
    let mut unknown_attr_idx = 0u32;

    for attr in &tag.attrs {
        match attr.name {
            "t" => entry.t = Some(parse_uint_cursor(c, f.t, attr, "S@t")?),
            "d" => entry.d = Some(parse_uint_cursor(c, f.d, attr, "S@d")?),
            "p" => entry.p = Some(parse_uint_cursor(c, f.p, attr, "S@p")?),
            "pE" => entry.p_e = Some(parse_uint_cursor(c, f.p_e, attr, "S@pE")?),
            "ssp" => entry.ssp = Some(parse_uint_cursor(c, f.ssp, attr, "S@ssp")?),
            "k" => entry.k = Some(parse_uint_cursor(c, f.k, attr, "S@k")?),
            "n" => entry.n = Some(parse_uint_cursor(c, f.n, attr, "S@n")?),
            "r" => {
                entry.r = Some(
                    c.try_map_int_str(f.r, attr.raw, |_| {
                        let value = parse_number(attr, "S@r")?;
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
    entry
        .validate(patterns)
        .map_err(|error| pin_timing_error(c, &tag, error))?;
    if first_extension.is_none()
        && let Some(name) = entry.non_sequential_attribute()
    {
        *first_extension = timing_attribute_offset(c, &tag, name);
    }
    Ok(entry)
}

fn timing_attribute_offset<'a>(
    c: &impl TextCursor<'a>,
    tag: &StartTag<'a>,
    name: &'static str,
) -> Option<usize> {
    let (_, attribute) = name.split_once('@')?;
    let attr = tag.attrs.iter().find(|attr| attr.name == attribute)?;
    c.byte_offset_of(attr.raw)
}

fn pin_timing_error<'a>(
    c: &mut impl TextCursor<'a>,
    tag: &StartTag<'a>,
    error: DashFormatError,
) -> DashFormatError {
    let name = match error {
        DashFormatError::InvalidAttribute { name, .. } => name,
        DashFormatError::InvalidNumber { context, .. } => context,
        _ => return error,
    };
    let field = match name {
        "S@p" => SegmentTimelineEntry::F.p,
        "S@pE" => SegmentTimelineEntry::F.p_e,
        "S@k" => SegmentTimelineEntry::F.k,
        "P@k" => crate::types::SegmentPatternRun::F.k,
        _ => return error,
    };
    let offset = timing_attribute_offset(c, tag, name);
    if let Some(offset) = offset {
        c.inspect_with_tracer(|tracer| tracer.invalidate_field_at(field, offset, &error));
    }
    error.at_byte(offset)
}

fn decode_pattern_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
    patterns: &mut PatternScope<'_>,
) -> DashFormatResult<crate::types::SegmentPattern> {
    use crate::types::SegmentPattern;

    let f = &SegmentPattern::F;
    let mut id = None;
    let mut runs = Vec::new();
    let mut unknown = 0;
    for attr in &tag.attrs {
        if attr.name == "id" {
            id = Some(map_uint_cursor(c, f.id, attr, "Pattern@id", |value| {
                patterns.register(value)?;
                Ok(value)
            })?);
        } else {
            c.record_str_indexed(f.unknown_attribute, unknown, attr.raw);
            unknown += 1;
        }
    }
    let id = id.ok_or(DashFormatError::MissingAttribute {
        element: "Pattern",
        name: "id",
    })?;
    if !tag.self_closing {
        let mut unknown = 0;
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            if dash_name(xml, &child)? == Some("P") {
                runs.push(xml.element(
                    c,
                    f.runs,
                    Some(runs.len() as u32),
                    child,
                    decode_pattern_run_cursor,
                )?);
            } else {
                let span = xml.skip(c, &child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown, span);
                unknown += 1;
            }
        }
    }
    if runs.is_empty() {
        let byte_offset = c.byte_offset_of(tag.name);
        c.try_map_str::<(), _, _>(f.runs, tag.name, |_| {
            Err(DashFormatError::InvalidAttribute {
                name: "Pattern",
                detail: "at least one P entry is required",
                byte_offset,
            })
        })?;
    }
    Ok(SegmentPattern { id, runs })
}

fn decode_pattern_run_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlReader<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<crate::types::SegmentPatternRun> {
    use crate::types::SegmentPatternRun;

    let f = &SegmentPatternRun::F;
    let mut run = SegmentPatternRun::default();
    let mut unknown = 0;
    for attr in &tag.attrs {
        match attr.name {
            "d" => run.d = Some(parse_uint_cursor(c, f.d, attr, "P@d")?),
            "r" => run.r = Some(parse_uint_cursor(c, f.r, attr, "P@r")?),
            "k" => run.k = Some(parse_uint_cursor(c, f.k, attr, "P@k")?),
            "ssp" => run.ssp = Some(parse_uint_cursor(c, f.ssp, attr, "P@ssp")?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown, attr.raw);
                unknown += 1;
            }
        }
    }
    if !tag.self_closing {
        let mut unknown = 0;
        while let Some(child) = xml.next_child(c, f.unknown_element)? {
            let span = xml.skip(c, &child, f.unknown_element)?;
            c.record_str_indexed(f.unknown_element, unknown, span);
            unknown += 1;
        }
    }
    run.validate()
        .map_err(|error| pin_timing_error(c, &tag, error))?;
    Ok(run)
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
    // Look up video/mp4 even when the source range spells it video&#47;mp4.
    c.try_map_token(field, attr.raw, &attr.value, |token| Ok(token.to_owned()))
}

fn record_non_empty_attribute<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    name: &'static str,
) -> DashFormatResult<String> {
    record_non_empty_token(c, field, attr, name, &attr.value)
}

fn record_scheme_id_uri<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    name: &'static str,
) -> DashFormatResult<String> {
    // DescriptorType and EventStreamType use xs:anyURI. Collapse XML whitespace
    // after expanding references only for the lookup token. The MPD model and
    // writer retain the XML-decoded spelling, including any referenced tabs.
    let token = if C::TRACING {
        collapse_uri_whitespace(&attr.value)
    } else {
        Cow::Borrowed(attr.value.as_ref())
    };
    record_non_empty_token(c, field, attr, name, &token)
}

fn collapse_uri_whitespace(value: &str) -> Cow<'_, str> {
    const SPACE: [char; 4] = [' ', '\t', '\r', '\n'];
    let trimmed = value.trim_matches(SPACE);
    if !trimmed.contains(SPACE) {
        return Cow::Borrowed(trimmed);
    }
    let mut collapsed = String::with_capacity(trimmed.len());
    for part in trimmed.split(SPACE).filter(|part| !part.is_empty()) {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(part);
    }
    Cow::Owned(collapsed)
}

fn record_non_empty_token<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    name: &'static str,
    token: &str,
) -> DashFormatResult<String> {
    c.try_map_token(field, attr.raw, token, |_| {
        if attr.value.trim().is_empty() {
            return Err(DashFormatError::InvalidAttribute {
                name,
                detail: "attribute must not be empty",
                byte_offset: None,
            });
        }
        Ok(attr.value.as_ref().to_owned())
    })
    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))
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
        c.try_map_checked_uint_str(
            field,
            attr.raw,
            |_| parse_rate(first.ok_or_else(invalid_count)?),
            |rate| AudioSamplingRate::Single(rate).validate(),
        )
    }
    .map_err(|e: DashFormatError| e.at_byte(c.byte_offset_of(attr.raw)))
}

// XML Schema whiteSpace=collapse applies after reference expansion. Any
// internal whitespace is invalid in a scalar number, even after collapsing.
// Keep attr.raw intact for the cursor and for root-relative diagnostics.
fn parse_number<N: std::str::FromStr>(
    attr: &Attribute<'_>,
    context: &'static str,
) -> DashFormatResult<N>
where
    N::Err: Into<NumberError>,
{
    attr.value
        .trim_matches([' ', '\t', '\r', '\n'])
        .parse::<N>()
        .map_err(|e| DashFormatError::number(context, e))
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
    map_uint_cursor(c, field, attr, context, Ok)
}

fn map_uint_cursor<'a, N, T>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    attr: &Attribute<'a>,
    context: &'static str,
    convert: impl FnOnce(N) -> DashFormatResult<T>,
) -> DashFormatResult<T>
where
    N: Copy + Into<u64> + std::str::FromStr<Err = std::num::ParseIntError>,
    T: InspectLabel,
{
    c.try_map_checked_uint_str(
        field,
        attr.raw,
        |_| parse_number::<N>(attr, context),
        convert,
    )
    .map_err(|e| e.at_byte(c.byte_offset_of(attr.raw)))
}

fn parse_positive_uint_cursor<'a, N>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    attr: &Attribute<'a>,
    context: &'static str,
) -> DashFormatResult<u64>
where
    N: Copy + Into<u64> + std::str::FromStr<Err = std::num::ParseIntError>,
{
    map_uint_cursor(c, field, attr, context, |value: N| match value.into() {
        0 => Err(DashFormatError::number(context, NumberError::Positive)),
        value => Ok(value),
    })
}

fn parse_f64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    attr: &Attribute<'a>,
    context: &'static str,
) -> DashFormatResult<f64> {
    c.try_map_float_str(field, attr.raw, |_| {
        let val = parse_number::<f64>(attr, context)?;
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
