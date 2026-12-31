//! A local request for one new TextEdit document. The picker can be hosted
//! out of process, and its popup is not part of the sheet's control tree.
//! Never infer a save from the disappearance of a button.
use super::*;

pub(in crate::engine) fn save_request(goal: &str) -> Option<(&str, &str)> {
    static REQUEST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"(?i)^(?:please )?(?:create|open|make) a new textedit document,? (?:then |and )?type "#,
            r#"(['"“‘])([a-z0-9][a-z0-9 ,.!?:-]{0,119})(['"”’]),? (?:then |and )?save (?:it )?to (?:the |my )?desktop as "#,
            r#"(['"“‘])([a-z0-9][a-z0-9 _-]{0,79})(['"”’])[.!]?$"#
        )).unwrap()
    });
    let (_, [a, body, b, c, name, d]) = REQUEST.captures(goal)?.extract();
    let paired = |l, r| matches!((l, r), ("'", "'") | ("\"", "\"") | ("“", "”") | ("‘", "’"));
    if !paired(a, b) || !paired(c, d) {
        return None;
    }
    [body, name]
        .iter()
        .all(|s| s.trim() == *s && quoted_literal(s) && !guard::injected(s))
        .then_some((body, name))
}

enum Change<'a> {
    Blank,
    Typed(&'a str),
    Sheet,
    Desktop,
    Named(&'a str),
    Saved { name: &'a str, body: &'a str },
}

fn complete(f: &Frame) -> bool {
    f.window.app == "TextEdit"
        && f.window.id != 0
        && f.window.pid != 0
        && complete_draft_view(f)
        && !guard::private_frame(f)
}

fn document_area(f: &Frame) -> Option<&Target> {
    if !complete(f) || f.save_sheet.is_some() || f.document.is_some() {
        return None;
    }
    let mut fields = f
        .targets
        .iter()
        .filter(|t| t.editable && !(t.role == "AXComboBox" && t.label == "font size"));
    let area = fields.next()?;
    (fields.next().is_none()
        && area.role == "AXTextArea"
        && area.label == "Text field"
        && !area.protected)
        .then_some(area)
}

fn blank(f: &Frame) -> Option<&Target> {
    let suffix = f.window.title.strip_prefix("Untitled")?;
    (f.blank_textedit
        && (suffix.is_empty()
            || suffix
                .strip_prefix(' ')
                .is_some_and(|n| n.parse::<u32>().is_ok()))
        && f.textedit_body_digest == Some(signature("")))
    .then(|| document_area(f))
    .flatten()
}

fn named(f: &Frame, name: &str) -> bool {
    f.save_name_digest == Some(signature(name))
}

fn matches_file(f: &Frame, name: &str) -> bool {
    ["", ".txt", ".rtf"]
        .iter()
        .any(|ext| f.desktop_name_digest == signature(format!("{name}{ext}")))
}

fn panel(f: &Frame) -> Result<SaveSheet> {
    f.save_sheet
        .filter(|s| s.parent != 0 && s.parent != f.window.id && s.name.valid() && s.button.valid())
        .context("Couldn’t verify TextEdit’s Save dialog. Check the name and folder manually.")
}

impl Run<'_> {
    pub(in crate::engine) async fn save_textedit(
        &mut self,
        c: &Session<'_>,
        body: &str,
        name: &str,
    ) -> Result<Value> {
        ensure!(
            self.origin == Origin::Local
                && self.literal_shortcut
                && self.confirmed_window.is_none(),
            "Type the new TextEdit document request directly in Hover."
        );
        ensure!(
            !c.k.redactor.secret(body) && !c.k.redactor.secret(name),
            "Remove private values from this step"
        );
        self.textedit_save = true;
        self.workflow_uncertain = true;
        self.step = 1;
        let dev = self.engine.device.clone();
        let cold = tokio::task::spawn_blocking(move || dev.textedit_stopped()).await?;
        let receipt = self
            .launch(c, Navigation::app("TextEdit"), None, 0., true)
            .await?;
        if receipt.preview {
            return Ok(receipt.value);
        }
        let pid = receipt
            .pid
            .context("Couldn’t locate TextEdit. No text sent.")?;
        let mut doc = self.launched_view(pid, receipt.window, false).await?;
        if let Some(button) = textedit_new_document_button(&doc) {
            let pick = window_pick(&button.id);
            doc = self
                .textedit_step(c, doc, Step::new("Click New Document"), pick, Change::Blank)
                .await?;
        } else if !cold || blank(&doc).is_none() {
            ensure!(
                document_area(&doc).is_some(),
                "Open a blank TextEdit document first. No input sent."
            );
            doc = self
                .textedit_step(
                    c,
                    doc,
                    shortcut("new_document"),
                    window_pick("window"),
                    Change::Blank,
                )
                .await?;
        }
        let area =
            blank(&doc).context("Couldn’t verify a blank TextEdit document. No text sent.")?;
        let pick = window_pick(&area.id);
        let type_body = Step {
            text: Some(body.into()),
            ..Step::new("Type in the new TextEdit document")
        };
        doc = self
            .textedit_step(c, doc, type_body, pick, Change::Typed(body))
            .await?;
        let mut sheet = self
            .textedit_step(
                c,
                doc,
                shortcut("save"),
                window_pick("window"),
                Change::Sheet,
            )
            .await?;
        // Command-Shift-D targets Desktop from either layout, without opening
        // Where or selecting a similarly named file from the sidebar.
        sheet = self
            .textedit_step(
                c,
                sheet,
                shortcut("desktop_folder"),
                window_pick("window"),
                Change::Desktop,
            )
            .await?;
        if !named(&sheet, name) {
            let rect = panel(&sheet)?.name;
            let field = sheet
                .targets
                .iter()
                .find(|t| t.editable && t.role == "AXTextField" && t.rect == rect)
                .context("Couldn’t identify Save As. Check the filename.")?;
            let pick = window_pick(&field.id);
            let rename = Step {
                text: Some(name.into()),
                ..Step::new("Set the Save As filename")
            };
            sheet = self
                .textedit_step(c, sheet, rename, pick, Change::Named(name))
                .await?;
        }
        let info = panel(&sheet)?;
        ensure!(
            info.desktop && named(&sheet, name),
            "Check the folder and filename. No Save click sent."
        );
        let save = sheet
            .targets
            .iter()
            .find(|t| t.role == "AXButton" && t.label == "Save" && t.rect == info.button)
            .context("Couldn’t identify the Save button.")?;
        let pick = window_pick(&save.id);
        self.textedit_step(
            c,
            sheet,
            Step::new(format!("Save “{name}” on Desktop")),
            pick,
            Change::Saved { name, body },
        )
        .await?;
        let answer =
            format!("TextEdit shows “{name}” saved on Desktop. I verified the document text.");
        self.log(
            "complete",
            &answer,
            "Checked the original document and its saved location",
            None,
            None,
            None,
        )?;
        Ok(json!({"answer":answer,"steps":self.step,"verified":true}))
    }

    async fn textedit_step(
        &mut self,
        c: &Session<'_>,
        mut before: Frame,
        mut step: Step,
        pick: Pick,
        change: Change<'_>,
    ) -> Result<Frame> {
        self.ready().await?;
        ensure!(
            complete(&before),
            "TextEdit’s window was incomplete or changed. No further input sent."
        );
        step.local_textedit = true;
        self.step += 1;
        self.tick = Some(Instant::now());
        let action = Action::resolve(&before, &step, &pick)?;
        self.execute_agent_action(
            c,
            &mut before,
            &step,
            &pick,
            &action,
            ActionChecks::default(),
        )
        .await?;
        // Poll observations only. A conflict, different sheet or unrelated
        // window must never receive another input, even if it has the same PID.
        let mut stable = None;
        let start = Instant::now();
        for ms in [80, 200, 380, 650, 1000, 1500, 2200, 3000] {
            tokio::time::sleep(Duration::from_millis(ms).saturating_sub(start.elapsed())).await;
            self.ready().await?;
            let view = match self.observe_action(false).await {
                // While a sheet animates the AX server can temporarily have no
                // window. Only retry reads, and only during this transition.
                Err(e)
                    if matches!(change, Change::Sheet | Change::Saved { .. })
                        && e.to_string() == platform::AX_UNREAD =>
                {
                    stable = None;
                    continue;
                }
                result => result?,
            };
            let after = self.checked_view(view, true)?;
            let same = after.window.id == before.window.id;
            let opened = self.opened_window(&before.window, &after.window);
            let allowed = match change {
                Change::Blank | Change::Sheet => opened,
                Change::Saved { .. } => after.window.id == panel(&before)?.parent,
                _ => false,
            };
            ensure!(
                after.window.pid == before.window.pid
                    && after.window.app == "TextEdit"
                    && (same || allowed),
                "Focus changed. Check TextEdit for a conflict or another dialog. No further input sent."
            );
            let ok = complete(&after)
                && match change {
                    Change::Blank => opened && blank(&after).is_some(),
                    Change::Typed(text) => {
                        same && after.textedit_body_digest == Some(signature(text))
                            && document_area(&after).is_some_and(|t| t.rect == action.target.rect)
                    }
                    Change::Sheet => {
                        opened && panel(&after).is_ok_and(|p| p.parent == before.window.id)
                    }
                    Change::Desktop | Change::Named(_) => {
                        let original = panel(&before)?;
                        same && panel(&after)
                            .is_ok_and(|p| p.parent == original.parent && p.desktop)
                            && match change {
                                Change::Named(name) => named(&after, name),
                                _ => {
                                    after.save_name_digest == before.save_name_digest
                                        && after.save_name_digest.is_some()
                                }
                            }
                    }
                    Change::Saved { name, body } => {
                        !same
                            && after.save_sheet.is_none()
                            && document_area(&after).is_some()
                            && after.textedit_body_digest == Some(signature(body))
                            && matches_file(&after, name)
                    }
                };
            if ok {
                let current = after.identity();
                if stable.as_ref() == Some(&current) {
                    self.log(
                        "verified",
                        &action.label(),
                        "Checked TextEdit twice",
                        None,
                        None,
                        None,
                    )?;
                    return Ok(after);
                }
                stable = Some(current);
            } else {
                stable = None;
            }
        }
        bail!("I couldn’t verify the TextEdit step. Check the document and Save dialog. I won’t repeat the input.")
    }
}

fn shortcut(key: &str) -> Step {
    Step {
        hotkey: Some(key.into()),
        ..Step::new(match key {
            "new_document" => "Press Command+N to create a document",
            "desktop_folder" => "Press Command+Shift+D to choose Desktop",
            _ => "Press Command+S to open the Save dialog",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_short_quoted_desktop_requests_bind_the_shortcut() {
        let request = "Create a new TextEdit document, type 'This is a test', save to Desktop as 'This is a test'.";
        assert_eq!(
            save_request(request),
            Some(("This is a test", "This is a test"))
        );
        for invalid in [
            request.replace("Desktop", "Downloads"),
            request.replace("as '", "as “"),
            request.replace("This is a test", "../other"),
            request.replace("This is a test", "my password"),
            request.replace("This is a test", "note.app"),
            format!("{request} Replace existing files."),
        ] {
            assert!(save_request(&invalid).is_none());
        }
    }

    #[test]
    fn serialized_steps_cannot_select_save_panel_shortcuts() {
        for key in ["new_document", "desktop_folder"] {
            let mut proposal = serde_json::to_value(shortcut(key)).unwrap();
            proposal["local_textedit"] = json!(true);
            if let Ok(step) = serde_json::from_value::<Step>(proposal) {
                assert!(!step.local_textedit && step.valid().is_err());
            }
        }
    }
}
