use std::ops::Range;
use std::str::FromStr;

use crate::{
    build_description::BuildDescription,
    dae::DaeManifest,
    model_description::{FMIMajorVersion, ValidationError, peek_fmi_major_version},
    schema::{
        validate_dae_manifest, validate_fmi2_model_description, validate_fmi3_model_description,
    },
    zip::{get_zip_entry, validate_zip_archive, zip_entry_exists},
};
use annotate_snippets::{AnnotationKind, Level, Renderer, Snippet, renderer::DecorStyle};

#[derive(Clone, Debug)]
pub struct ValidationSection {
    pub name: String,
    pub problems: Vec<String>,
}

impl ValidationSection {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.problems.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct ValidationReport {
    pub sections: Vec<ValidationSection>,
}

impl ValidationReport {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.sections.iter().all(ValidationSection::passed)
    }

    pub fn add_section(&mut self, name: String, problems: Vec<String>) {
        self.sections.push(ValidationSection { name, problems });
    }
}

/// Split a span into per-line segments so `annotate-snippets` can elide long lines with `...`.
fn split_range_by_line(source: &str, range: &Range<usize>) -> Vec<Range<usize>> {
    let start = range.start.min(source.len());
    let end = range.end.min(source.len());
    if start >= end {
        return vec![];
    }

    let Some(segment) = source.get(start..end) else {
        return vec![];
    };
    if !segment.contains('\n') {
        return vec![range.clone()];
    }

    let mut spans = vec![];
    let mut line_start = start;
    for (relative, _) in segment.match_indices('\n') {
        let line_end = start.saturating_add(relative);
        if line_end > line_start {
            spans.push(line_start..line_end);
        }
        line_start = start.saturating_add(relative).saturating_add(1);
    }
    if line_start < end {
        spans.push(line_start..end);
    }
    spans
}

fn render_xml_error(
    source: &str,
    err: &ValidationError,
    use_unicode: bool,
    width: Option<usize>,
) -> String {
    let mut snippet = Snippet::source(source);

    let ranges: Vec<Range<usize>> = err
        .range
        .iter()
        .flat_map(|range| split_range_by_line(source, range))
        .collect();

    if !ranges.is_empty() {
        snippet = snippet.path("modelDescription.xml");
    }

    for range in ranges {
        snippet = snippet.annotation(AnnotationKind::Primary.span(range));
    }

    let report = &[Level::ERROR.primary_title(&err.message).element(snippet)];

    let mut renderer = if use_unicode {
        Renderer::styled().decor_style(DecorStyle::Unicode)
    } else {
        Renderer::plain()
    };

    if let Some(term_width) = width {
        renderer = renderer.term_width(term_width);
    }

    renderer.render(report)
}

pub fn create_validation_report(
    fmu_file: &str,
    use_unicode: bool,
    width: Option<usize>,
) -> ValidationReport {
    let mut report = ValidationReport { sections: vec![] };

    report.add_section("ZIP archive".to_string(), validate_zip_archive(fmu_file));

    let mut section = ValidationSection {
        name: "modelDescription.xml (schema)".to_string(),
        problems: vec![],
    };

    let model_desciption_xml = match get_zip_entry(fmu_file, "modelDescription.xml") {
        Ok(text) => text,
        Err(e) => {
            section.problems.push(e.to_string());
            return report;
        }
    };

    let fmi_major_version = match peek_fmi_major_version(&model_desciption_xml) {
        Ok(version) => version,
        Err(err) => {
            section.problems.push(err.to_string());
            return report;
        }
    };

    let schema_problems = match fmi_major_version {
        FMIMajorVersion::V2 => validate_fmi2_model_description(model_desciption_xml.as_bytes()),
        FMIMajorVersion::V3 => validate_fmi3_model_description(model_desciption_xml.as_bytes()),
    };

    report.add_section("modelDescription.xml (schema)".to_string(), schema_problems);

    // Model description (semantic)
    {
        let mut section = ValidationSection {
            name: "modelDescription.xml (semantic)".to_string(),
            problems: vec![],
        };

        let opt = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..roxmltree::ParsingOptions::default()
        };

        let doc = match roxmltree::Document::parse_with_options(&model_desciption_xml, opt) {
            Ok(doc) => doc,
            Err(err) => {
                section.problems.push(err.to_string());
                report.sections.push(section);
                return report;
            }
        };

        let root = doc.root_element();

        let semantic_errors = match &fmi_major_version {
            FMIMajorVersion::V2 => {
                match crate::model_description::fmi2::ModelDescription::from_node(&root) {
                    Ok(model_description) => model_description.validate(),
                    Err(err) => {
                        section.problems.push(err.to_string());
                        report.sections.push(section);
                        return report;
                    }
                }
            }
            FMIMajorVersion::V3 => {
                match crate::model_description::fmi3::ModelDescription::from_node(&root) {
                    Ok(model_description) => model_description.validate(),
                    Err(err) => {
                        section.problems.push(err.to_string());
                        report.sections.push(section);
                        return report;
                    }
                }
            }
        };

        for error in semantic_errors.into_iter() {
            let message = render_xml_error(&model_desciption_xml, &error, use_unicode, width);
            section.problems.push(message);
        }

        report.sections.push(section);
    }

    // sources/buildDescription.xml
    {
        let has_buid_description =
            zip_entry_exists(fmu_file, "sources/buildDescription.xml").unwrap_or_default();

        if has_buid_description {
            let mut section = ValidationSection {
                name: "sources/buildDescription.xml".to_string(),
                problems: vec![],
            };

            let text = match get_zip_entry(fmu_file, "sources/buildDescription.xml") {
                Ok(text) => text,
                Err(err) => {
                    section.problems.push(err.to_string());
                    report.sections.push(section);
                    return report;
                }
            };

            if let Err(e) = BuildDescription::from_str(&text) {
                section.problems.push(e.to_string());
            }

            report.sections.push(section);
        }
    }

    // extra/org.fmi-standard.fmi-ls-dae/fmi-ls-manifest.xml
    {
        let xml_path = "extra/org.fmi-standard.fmi-ls-dae/fmi-ls-manifest.xml";

        let file_exists = zip_entry_exists(fmu_file, xml_path).unwrap_or_default();

        if file_exists {
            let mut section = ValidationSection {
                name: xml_path.to_string(),
                problems: vec![],
            };

            let text = match get_zip_entry(fmu_file, "sources/buildDescription.xml") {
                Ok(text) => text,
                Err(err) => {
                    section.problems.push(err.to_string());
                    report.sections.push(section);
                    return report;
                }
            };

            section
                .problems
                .extend(validate_dae_manifest(text.as_bytes()));

            if let Err(e) = DaeManifest::from_str(&text) {
                section.problems.push(e.to_string());
            }
        }
    }

    report
}
