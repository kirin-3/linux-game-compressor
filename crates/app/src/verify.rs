//! Checks of single output files, several at a time.
use crate::{envelope_registry, pack_registry, registry};
use compressor_core::{
    journal::{display_path, JournalEntry},
    planning::hash_input,
    registry::{PackFormat, PackMember, TransformerRegistry},
    Action, ConvertSettings, Entry, Manifest, StoredPath,
};
use compressor_media::{audio::AudioTransformer, webp::WebpTransformer};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// What checking one manifest record found.
pub(crate) struct Check {
    /// Whether the record adds to the number of checked files.
    pub counted: bool,
    pub error: Option<String>,
}

struct Pack {
    format: Option<Arc<dyn PackFormat>>,
    /// Its members, or why they could not be listed.
    directory: Result<HashMap<String, PackMember>, String>,
    /// The pack could not be rebuilt, so the output holds the original.
    failure: bool,
}

pub(crate) struct Outputs {
    output: PathBuf,
    pub manifest: Manifest,
    planned: HashMap<(StoredPath, Option<String>), usize>,
    packs: HashMap<StoredPath, Pack>,
    transformers: TransformerRegistry,
}

impl Outputs {
    pub fn new(output: &Path, manifest: Manifest) -> Self {
        let planned: HashMap<_, _> = manifest
            .plan
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| ((entry.path.clone(), entry.member.clone()), index))
            .collect();
        let formats = pack_registry();
        let mut packs = HashMap::new();
        for record in &manifest.entries {
            if record.member.is_none() || packs.contains_key(&record.path) {
                continue;
            }
            let format =
                planned
                    .get(&(record.path.clone(), None))
                    .and_then(|&index| match &manifest.plan.entries[index].action {
                        Action::Rebuild { format } => formats.get(format),
                        _ => None,
                    });
            let directory = match &format {
                Some(format) => format
                    .read_directory(&output.join(&record.path.0))
                    .map(|members| {
                        members
                            .into_iter()
                            .map(|member| (member.name.clone(), member))
                            .collect()
                    })
                    .map_err(|error| error.to_string()),
                None => Err("missing pack format".into()),
            };
            packs.insert(
                record.path.clone(),
                Pack {
                    format,
                    directory,
                    failure: false,
                },
            );
        }
        for record in &manifest.entries {
            if record.member.is_none() {
                if let Some(pack) = packs.get_mut(&record.path) {
                    pack.failure = record.failure;
                }
            }
        }
        Self {
            output: output.to_owned(),
            manifest,
            planned,
            packs,
            transformers: registry(),
        }
    }

    fn planned(&self, record: &JournalEntry) -> Option<&Entry> {
        self.planned
            .get(&(record.path.clone(), record.member.clone()))
            .map(|&index| &self.manifest.plan.entries[index])
    }

    /// Check every record, one per core at a time. The results are in the order
    /// of the records, with `None` for a record that names no output to check.
    pub async fn check_all(self: &Arc<Self>) -> io::Result<Vec<Option<Check>>> {
        // The longest first, so that no single check is left running at the end.
        let mut order: Vec<usize> = (0..self.manifest.entries.len()).collect();
        order.sort_by_cached_key(|&index| {
            let cost = self
                .planned(&self.manifest.entries[index])
                .map_or(0, compressor_core::job::expected_cost);
            std::cmp::Reverse(cost)
        });
        let mut order = order.into_iter();
        let mut running = JoinSet::new();
        let mut checks: Vec<_> = self.manifest.entries.iter().map(|_| None).collect();
        let workers = std::thread::available_parallelism().map_or(1, usize::from);
        loop {
            while running.len() < workers {
                let Some(index) = order.next() else { break };
                let outputs = self.clone();
                running.spawn(async move { (index, outputs.check(index).await) });
            }
            let Some(finished) = running.join_next().await else {
                return Ok(checks);
            };
            let (index, check) = finished.map_err(io::Error::other)?;
            checks[index] = check?;
        }
    }

    async fn check(&self, index: usize) -> io::Result<Option<Check>> {
        let record = &self.manifest.entries[index];
        let check = |error: Option<String>| {
            let name = display_path(&record.path, record.member.as_deref());
            Ok(Some(Check {
                counted: true,
                error: error.map(|error| format!("{}: {error}", name.0.display())),
            }))
        };
        if record.outcome == "removed" && record.member.is_none() {
            let exists = std::fs::symlink_metadata(self.output.join(&record.path.0)).is_ok();
            return check(exists.then(|| "removed file exists".into()));
        }
        let Some(hash) = &record.output_hash else {
            return Ok(None);
        };
        let converted = record.outcome.starts_with("converted");
        if record.member.is_some() {
            if !converted {
                return Ok(None);
            }
            return check(self.check_member(record, hash).await?);
        }
        match hash_input(&self.output.join(&record.path.0)) {
            Ok((_, actual)) if &actual == hash => {}
            _ => return check(Some("hash mismatch".into())),
        }
        if !converted {
            return check(None);
        }
        let checked = self.check_file(record).await?;
        check(checked.err().map(|error| error.to_string()))
    }

    /// Why a converted pack member is damaged, if it is.
    async fn check_member(&self, record: &JournalEntry, hash: &str) -> io::Result<Option<String>> {
        let pack = &self.packs[&record.path];
        if pack.failure {
            return Ok(None);
        }
        let Some(format) = &pack.format else {
            return Ok(Some("missing pack format".into()));
        };
        let directory = match &pack.directory {
            Ok(directory) => directory,
            Err(error) => return Ok(Some(error.clone())),
        };
        let bytes = record
            .member
            .as_ref()
            .and_then(|name| directory.get(name))
            .ok_or_else(|| io::Error::other("member missing"))
            .and_then(|member| format.read_member(&self.output.join(&record.path.0), member));
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => return Ok(Some(error.to_string())),
        };
        if blake3::hash(&bytes).to_hex().as_str() != hash {
            return Ok(Some("hash mismatch".into()));
        }
        let Some(Action::Convert {
            encoder, settings, ..
        }) = self.planned(record).map(|entry| &entry.action)
        else {
            return Ok(Some("missing conversion settings".into()));
        };
        let Some(transformer) = self.transformers.get(encoder) else {
            return Ok(Some("missing transformer".into()));
        };
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), bytes)?;
        // A matching hash identifies the bytes already checked against their source at conversion time.
        let checked = transformer
            .validate(
                file.path(),
                file.path(),
                settings,
                &CancellationToken::new(),
            )
            .await;
        Ok(checked.err().map(|error| error.to_string()))
    }

    /// Decode a converted loose file. The outer error is one of the check itself.
    async fn check_file(&self, record: &JournalEntry) -> io::Result<io::Result<()>> {
        let path = self.output.join(&record.path.0);
        let source = self.manifest.plan.input_root.0.join(&record.path.0);
        let cancel = CancellationToken::new();
        let action = self.planned(record).map(|planned| &planned.action);
        Ok(match action {
            Some(Action::Convert {
                encoder,
                settings,
                envelope: Some(envelope),
                ..
            }) => {
                let (Some(transformer), Some(handler)) = (
                    self.transformers.get(encoder),
                    envelope_registry().get(&envelope.format),
                ) else {
                    return Ok(Err(io::Error::other("missing transformer or envelope")));
                };
                let unwrap = |path: &Path| {
                    std::fs::read(path).and_then(|data| handler.unwrap(&data, &envelope.params))
                };
                let (source, result) = match (unwrap(&source), unwrap(&path)) {
                    (Ok(source), Ok(result)) => (source, result),
                    (Err(error), _) | (_, Err(error)) => return Ok(Err(error)),
                };
                let input_temp = tempfile::NamedTempFile::new()?;
                let output_temp = tempfile::NamedTempFile::new()?;
                std::fs::write(input_temp.path(), source)?;
                std::fs::write(output_temp.path(), result)?;
                transformer
                    .validate(input_temp.path(), output_temp.path(), settings, &cancel)
                    .await
            }
            Some(Action::Convert {
                encoder,
                settings: settings @ ConvertSettings::Video(_),
                ..
            }) => match self.transformers.get(encoder) {
                Some(transformer) => {
                    transformer
                        .validate(&source, &path, settings, &cancel)
                        .await
                }
                None => Err(io::Error::other("missing transformer")),
            },
            Some(Action::Convert {
                settings: ConvertSettings::Image(_),
                ..
            }) => WebpTransformer::validate_output(&path, &cancel).await,
            Some(Action::Convert {
                settings: settings @ ConvertSettings::Audio(_),
                ..
            }) => AudioTransformer::validate_output(&path, settings, &cancel, &cancel).await,
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing conversion settings",
            )),
        })
    }
}
