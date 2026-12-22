//! XML event body parsing (quick_xml is confined to this module).

use super::event_format::stacked_header_value;
use super::{EslMessage, EslParser};
use crate::error::{EslError, EslResult};
use crate::event::EslEvent;
use crate::headers::normalize_header_key;
use crate::LossyValues;

/// The header elements read so far under one name, one after the other.
///
/// The switch writes an array as such a run and marks it no other way. Repeats
/// further apart are a header the event holds twice: the last one wins, as it
/// does in a plain event.
#[derive(Default)]
struct HeaderRun {
    tag: String,
    items: Vec<String>,
}

impl HeaderRun {
    fn push(&mut self, tag: String, item: String, event: &mut EslEvent) {
        if self.tag != tag {
            self.flush(event);
            self.tag = tag;
        }
        self.items
            .push(item);
    }

    fn flush(&mut self, event: &mut EslEvent) {
        if !self
            .items
            .is_empty()
        {
            event.set_header(
                std::mem::take(&mut self.tag),
                stacked_header_value(std::mem::take(&mut self.items)),
            );
        }
    }
}

impl EslParser {
    /// Box a quick_xml error as the source of `EslError::XmlError`, keeping the
    /// dependency type out of the signature.
    fn xml_err<E: std::error::Error + Send + Sync + 'static>(e: E) -> EslError {
        EslError::XmlError(Box::new(e))
    }

    /// Parse XML event using quick_xml.
    ///
    /// FreeSWITCH XML event format:
    /// ```xml
    /// <event>
    ///   <headers>
    ///     <Event-Name>HEARTBEAT</Event-Name>
    ///     <Core-UUID>abc-123</Core-UUID>
    ///   </headers>
    ///   <body>...</body>
    /// </event>
    /// ```
    ///
    /// Header values are percent-encoded, the body is not.
    // qual:allow(complexity, max_cyclomatic=20) reason: "one pull-parser state machine over shared flags"
    // qual:allow(srp, slm) reason: "one pull-parser state machine over shared flags"
    pub(super) fn parse_xml_event(&self, message: EslMessage) -> EslResult<EslEvent> {
        use quick_xml::events::Event as XmlEvent;
        use quick_xml::Reader;

        let EslMessage {
            body,
            raw_body,
            lossy_values,
            ..
        } = message;
        let body = body.ok_or_else(|| EslError::protocol_error("XML event missing body"))?;

        let mut reader = Reader::from_str(&body);
        let mut event = EslEvent::new();
        let mut in_headers = false;
        let mut current_tag: Option<String> = None;
        let mut run = HeaderRun::default();
        let mut lossy_headers = LossyValues::default();
        let mut in_body = false;
        // quick-xml splits text around entity references ("Smith &amp; Jones"
        // arrives as Text, GeneralRef, Text), so fragments accumulate here and
        // flush on the End tag.
        let mut text_buf = String::new();

        loop {
            match reader.read_event() {
                Ok(XmlEvent::Start(ref e)) => {
                    let tag = e
                        .name()
                        .as_ref()
                        .to_string();
                    match tag.as_str() {
                        "headers" => in_headers = true,
                        "body" => in_body = true,
                        _ if in_headers => {
                            text_buf.clear();
                            current_tag = Some(tag);
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if in_headers => {
                    run.push(
                        e.name()
                            .as_ref()
                            .to_string(),
                        String::new(),
                        &mut event,
                    );
                }
                Ok(XmlEvent::End(ref e)) => {
                    let tag = e
                        .name()
                        .as_ref()
                        .to_string();
                    match tag.as_str() {
                        "headers" => {
                            run.flush(&mut event);
                            in_headers = false;
                        }
                        "body" => {
                            if !text_buf.is_empty() {
                                event.set_body(std::mem::take(&mut text_buf));
                            }
                            in_body = false;
                        }
                        _ if in_headers => {
                            if let Some(tag) = current_tag.take() {
                                let value = Self::decode_value(
                                    &normalize_header_key(&tag),
                                    &std::mem::take(&mut text_buf),
                                    "event header",
                                    Self::lossy_sink(self.strict_header_utf8, &mut lossy_headers),
                                )?;
                                run.push(tag, value, &mut event);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::Text(ref e)) => {
                    if in_body || current_tag.is_some() {
                        text_buf.push_str(e);
                    }
                }
                Ok(XmlEvent::GeneralRef(ref e)) if in_body || current_tag.is_some() => {
                    let resolved = Self::resolve_entity(e)?;
                    text_buf.push_str(&resolved);
                }
                Ok(XmlEvent::Eof) => break,
                Err(e) => return Err(Self::xml_err(e)),
                _ => {}
            }
        }

        event.set_lossy_values(lossy_headers);
        Self::carry_lossy_signal(&mut event, lossy_values, raw_body);
        Ok(event)
    }

    /// Resolve an XML entity reference (`&name;` or `&#num;`) to its string value.
    fn resolve_entity(entity: &quick_xml::events::BytesRef<'_>) -> EslResult<String> {
        if let Some(ch) = entity
            .resolve_char_ref()
            .map_err(Self::xml_err)?
        {
            return Ok(ch.to_string());
        }
        let name: &str = entity;
        match quick_xml::escape::resolve_xml_entity(name) {
            Some(s) => Ok(s.to_string()),
            None => Err(EslError::protocol_error(format!(
                "unknown XML entity: &{name};"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EslEventType, EventFormat};
    use crate::headers::EventHeader;
    use crate::protocol::MessageType;
    use crate::HeaderLookup;
    use indexmap::IndexMap;

    #[test]
    fn test_parse_event_xml_heartbeat() {
        let mut parser = EslParser::new();
        let xml_body = "\
<event>\n\
  <headers>\n\
    <Event-Name>HEARTBEAT</Event-Name>\n\
    <Core-UUID>abc-123</Core-UUID>\n\
    <Up-Time>0 years, 1 day</Up-Time>\n\
  </headers>\n\
</event>";
        let envelope = format!(
            "Content-Length: {}\nContent-Type: text/event-xml\n\n",
            xml_body.len()
        );
        let data = format!("{}{}", envelope, xml_body);

        parser
            .add_data(data.as_bytes())
            .unwrap();
        let message = parser
            .parse_message()
            .unwrap()
            .unwrap();
        let event = parser
            .parse_event(message, EventFormat::Xml)
            .unwrap();

        assert_eq!(event.event_type(), Some(EslEventType::Heartbeat));
        assert_eq!(event.header(EventHeader::CoreUuid), Some("abc-123"));
        assert_eq!(event.header_str("Up-Time"), Some("0 years, 1 day"));
    }

    #[test]
    fn test_parse_event_xml_with_body() {
        let mut parser = EslParser::new();
        let xml_body = "\
<event>\n\
  <headers>\n\
    <Event-Name>BACKGROUND_JOB</Event-Name>\n\
    <Job-UUID>def-456</Job-UUID>\n\
  </headers>\n\
  <body>+OK result data</body>\n\
</event>";
        let envelope = format!(
            "Content-Length: {}\nContent-Type: text/event-xml\n\n",
            xml_body.len()
        );
        let data = format!("{}{}", envelope, xml_body);

        parser
            .add_data(data.as_bytes())
            .unwrap();
        let message = parser
            .parse_message()
            .unwrap()
            .unwrap();
        let event = parser
            .parse_event(message, EventFormat::Xml)
            .unwrap();

        assert_eq!(event.event_type(), Some(EslEventType::BackgroundJob));
        assert_eq!(event.header(EventHeader::JobUuid), Some("def-456"));
        assert_eq!(event.body(), Some("+OK result data"));
    }

    #[test]
    fn test_parse_event_xml_ampersand_escaped() {
        let mut parser = EslParser::new();
        let xml_body = "\
<event>\n\
  <headers>\n\
    <Event-Name>CHANNEL_CREATE</Event-Name>\n\
    <Caller-Caller-ID-Name>Smith &amp; Jones</Caller-Caller-ID-Name>\n\
    <variable_sip_h_Subject>Test &lt;1&gt; &amp; Test &lt;2&gt;</variable_sip_h_Subject>\n\
  </headers>\n\
</event>";
        let envelope = format!(
            "Content-Length: {}\nContent-Type: text/event-xml\n\n",
            xml_body.len()
        );
        let data = format!("{}{}", envelope, xml_body);

        parser
            .add_data(data.as_bytes())
            .unwrap();
        let message = parser
            .parse_message()
            .unwrap()
            .unwrap();
        let event = parser
            .parse_event(message, EventFormat::Xml)
            .unwrap();

        assert_eq!(event.event_type(), Some(EslEventType::ChannelCreate));
        assert_eq!(
            event.header_str("Caller-Caller-ID-Name"),
            Some("Smith & Jones")
        );
        assert_eq!(
            event.variable_str("sip_h_Subject"),
            Some("Test <1> & Test <2>")
        );
    }

    fn parse_headers_xml(parser: &EslParser, headers: &str) -> EslResult<EslEvent> {
        let message = EslMessage::new(
            MessageType::Event,
            IndexMap::from([("Content-Type".to_string(), "text/event-xml".to_string())]),
            Some(format!(
                "<event>\n<headers>\n{headers}\n</headers>\n<body>50%25 a%40b</body>\n</event>"
            )),
        );
        parser.parse_event(message, EventFormat::Xml)
    }

    /// `switch_event_xmlize` URL-encodes each header value, and only those.
    #[test]
    fn xml_header_values_are_percent_decoded() {
        let event = parse_headers_xml(
            &EslParser::new(),
            "<Event-Name>CHANNEL_CREATE</Event-Name>\n<Channel-Name>sofia/internal/1000%40example.com</Channel-Name>",
        )
        .unwrap();
        assert_eq!(
            event.channel_name(),
            Some("sofia/internal/1000@example.com")
        );
        assert_eq!(event.body(), Some("50%25 a%40b"));
        assert!(event
            .lossy_values()
            .is_empty());
    }

    #[test]
    fn xml_header_values_that_are_not_utf8_are_reported() {
        let headers =
            "<Event-Name>CUSTOM</Event-Name>\n<x-name>ok</x-name>\n<x-name>Andr%E9</x-name>";
        let event = parse_headers_xml(&EslParser::new(), headers).unwrap();
        assert_eq!(event.header_str("x-name"), Some("ARRAY::ok|:Andr\u{FFFD}"));
        let lossy: Vec<(&str, &str)> = event
            .lossy_values()
            .iter()
            .map(|v| (v.key(), v.raw_value()))
            .collect();
        assert_eq!(lossy, [("x-name", "Andr%E9")]);

        let strict = EslParser::new().with_strict_header_utf8(true);
        assert!(matches!(
            parse_headers_xml(&strict, headers),
            Err(EslError::InvalidUtf8InHeader { .. })
        ));
    }

    /// An array is written as a run of one element per item. A header the event
    /// holds twice, as one fired with `sendevent` does `Event-Name`, is not one.
    #[test]
    fn xml_runs_of_one_element_are_an_array() {
        let event = parse_headers_xml(
            &EslParser::new(),
            "<Event-Name>CUSTOM</Event-Name>\n\
             <X-Stack>a%40b</X-Stack>\n<X-Stack></X-Stack>\n<X-Stack/>\n<X-Stack>c</X-Stack>\n\
             <X-One>d</X-One>\n\
             <Event-Name>CUSTOM</Event-Name>\n\
             <X-One>e</X-One>",
        )
        .unwrap();
        assert_eq!(event.event_type(), Some(EslEventType::Custom));
        assert_eq!(event.header_str("X-Stack"), Some("ARRAY::a@b|:|:|:c"));
        assert_eq!(event.header_str("X-One"), Some("e"));
    }

    #[test]
    fn xml_event_non_utf8_text_carries_lossy_signal() {
        let mut parser = EslParser::new();
        let xml_body: &[u8] = b"<event>\n  <headers>\n    <Event-Name>CHANNEL_CREATE</Event-Name>\n    <Caller-Caller-ID-Name>Andr\xE9</Caller-Caller-ID-Name>\n  </headers>\n</event>";
        let mut data = format!(
            "Content-Length: {}\nContent-Type: text/event-xml\n\n",
            xml_body.len()
        )
        .into_bytes();
        data.extend_from_slice(xml_body);

        parser
            .add_data(&data)
            .unwrap();
        let message = parser
            .parse_message()
            .unwrap()
            .unwrap();
        let event = parser
            .parse_event(message, EventFormat::Xml)
            .unwrap();

        assert_eq!(event.event_type(), Some(EslEventType::ChannelCreate));
        assert_eq!(
            event.header_str("Caller-Caller-ID-Name"),
            Some("Andr\u{FFFD}")
        );
        assert_eq!(event.raw_body(), Some(xml_body));
    }
}
