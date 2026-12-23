use serde_json::Value;

#[derive(Default)]
pub(crate) struct LocalForm {
    pub prompt: String,
    pub request_id: Option<String>,
    pub status: String,
    pub text: String,
    pub pending: bool,
    pub started: Option<std::time::Instant>,
    pub first_visible_seconds: Option<f64>,
    pub snapshot: Option<Value>,
    pub poll_at: Option<std::time::Instant>,
}

impl LocalForm {
    pub fn active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "starting" | "generating" | "cancelling"
        )
    }
    pub fn apply_snapshot(&mut self, request_id: &str, snapshot: Value) {
        if self.request_id.as_deref() != Some(request_id)
            || snapshot["request_id"].as_str() != Some(request_id)
        {
            return;
        }
        if let (Some(text), Some(status)) = (snapshot["text"].as_str(), snapshot["status"].as_str())
        {
            if self.first_visible_seconds.is_none() && !text.is_empty() {
                self.first_visible_seconds = self.started.map(|t| t.elapsed().as_secs_f64());
            }
            self.text = text.to_owned();
            self.status = status.to_owned();
            self.snapshot = Some(snapshot);
        }
    }
}

pub(crate) enum Action {
    Start(String),
    Cancel(String),
}

pub(crate) fn render(ui: &mut eframe::egui::Ui, form: &mut LocalForm) -> Option<Action> {
    ui.heading("로컬 모델 실행");
    ui.add(
        eframe::egui::TextEdit::multiline(&mut form.prompt)
            .desired_rows(3)
            .hint_text("모델에 보낼 내용"),
    );
    let mut action = None;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !form.active() && !form.pending && !form.prompt.trim().is_empty(),
                eframe::egui::Button::new("생성"),
            )
            .clicked()
        {
            action = Some(Action::Start(form.prompt.clone()));
        }
        if ui
            .add_enabled(
                form.active() && !form.pending && form.status != "cancelling",
                eframe::egui::Button::new("생성 취소"),
            )
            .clicked()
        {
            if let Some(id) = &form.request_id {
                action = Some(Action::Cancel(id.clone()));
            }
        }
    });
    let label = match form.status.as_str() {
        "starting" => "준비 중",
        "generating" => "생성 중",
        "cancelling" => "취소 중",
        "completed" => "완료",
        "cancelled" => "취소됨",
        "failed" => "실패",
        _ => "",
    };
    if !label.is_empty() {
        ui.label(format!("상태: {label}"));
    }
    if !form.text.is_empty() {
        ui.label(&form.text);
    }
    if let Some(snapshot) = &form.snapshot {
        if let Some(error) = snapshot["error"].as_str() {
            ui.colored_label(eframe::egui::Color32::RED, error);
        }
        if let Some(tps) = snapshot["decode_tps"].as_f64() {
            ui.label(format!("생성 속도: {tps:.2} 토큰/초"));
        }
        if let Some(ttft) = form.first_visible_seconds {
            ui.label(format!("화면 첫 출력: {ttft:.2}초"));
        }
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_snapshot_preserves_active_request_and_draft() {
        let mut form = LocalForm {
            request_id: Some("new".into()),
            prompt: "edited".into(),
            text: "current".into(),
            ..Default::default()
        };
        form.apply_snapshot(
            "old",
            serde_json::json!({"request_id":"old", "text":"stale", "status":"completed"}),
        );
        assert_eq!(form.text, "current");
        assert_eq!(form.prompt, "edited");
        assert_eq!(form.request_id.as_deref(), Some("new"));
    }
    #[test]
    fn current_snapshot_updates_stream_and_terminal_state() {
        let mut form = LocalForm {
            request_id: Some("r".into()),
            started: Some(std::time::Instant::now()),
            ..Default::default()
        };
        form.apply_snapshot(
            "r",
            serde_json::json!({"request_id":"r", "text":"안녕", "status":"completed"}),
        );
        assert_eq!(form.text, "안녕");
        assert_eq!(form.status, "completed");
        assert!(form.first_visible_seconds.is_some());
    }

    #[test]
    fn local_model_panel_sends_request_and_renders_streamed_text() {
        use eframe::egui;
        let project: domain::Project = serde_json::from_value(serde_json::json!({
            "id":"a", "name":"a", "path":"C:/work",
            "draft":{"title":"","scope":[],"requirements":[],"acceptance":[],"mandatory_questions":[],"required_failures":[],"optional_issues":[],"base_revision":""},
            "draft_hash":"h", "approved":null,
            "model_settings":{"provider":"local","model":"C:/model.gguf","capabilities":{"streaming":true,"tools":false,"context_tokens":1152}}
        })).unwrap();
        let (tx, work) = std::sync::mpsc::sync_channel(8);
        let (_reply_tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut app = crate::App {
            state: crate::State {
                selected: Some("a".into()),
                project: Some(project),
                ..Default::default()
            },
            tx,
            rx,
            cancel_startup: Default::default(),
        };
        app.state.local_forms.entry("a".into()).or_default().prompt = "안녕".into();
        let ctx = egui::Context::default();
        let frame = |app: &mut crate::App, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200., 4000.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| app.render(ctx),
            )
        };
        let output = frame(&mut app, vec![]);
        let position = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.job.text == "생성" => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            })
            .next_back()
            .unwrap();
        frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        frame(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let request_id = match work.try_recv().unwrap().command {
            domain::Command::StartLocalGeneration {
                project_id,
                request_id,
                prompt,
                max_new_tokens,
            } => {
                assert_eq!(
                    (project_id.as_str(), prompt.as_str(), max_new_tokens),
                    ("a", "안녕", 128)
                );
                request_id
            }
            _ => panic!("unexpected command"),
        };
        app.apply(crate::worker::Reply {
            kind: crate::worker::Kind::LocalStart {
                project_id: "a".into(),
                request_id: request_id.clone(),
            },
            result: Ok(domain::ResponseData::Empty),
        });
        frame(&mut app, vec![]);
        assert!(matches!(
            work.try_recv().unwrap().command,
            domain::Command::GetLocalGeneration { .. }
        ));
        app.apply(crate::worker::Reply { kind: crate::worker::Kind::LocalPoll { project_id:"a".into(), request_id:request_id.clone() }, result: Ok(domain::ResponseData::Data(serde_json::json!({"request_id":request_id,"status":"generating","text":"반가워요"}))) });
        let output = frame(&mut app, vec![]);
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape, egui::epaint::Shape::Text(text) if text.galley.job.text == "반가워요")));
    }
}
