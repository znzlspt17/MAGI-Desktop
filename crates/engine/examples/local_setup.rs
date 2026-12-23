//! 이미 실행 중인 격리 엔진에 벤치마크 프로젝트와 로컬 모델을 등록한다.
#[cfg(windows)]
fn parse(args: &[String]) -> Result<(String, String, String), String> {
    if let [pipe, project, model] = args {
        if pipe.starts_with(r"\\.\pipe\")
            && pipe.len() > r"\\.\pipe\".len()
            && !pipe.contains('\0')
            && std::path::Path::new(project).is_absolute()
            && std::path::Path::new(model).is_absolute()
        {
            return Ok((pipe.clone(), project.clone(), model.clone()));
        }
    }
    Err("usage: local_setup <local-pipe> <absolute-project-dir> <absolute-model.gguf>".into())
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use domain::{Command, ModelCapabilities, Request, ResponseData};
    let (pipe, project, model) = parse(&std::env::args().skip(1).collect::<Vec<_>>())?;
    let project = std::fs::canonicalize(project)?;
    let model = std::fs::canonicalize(model)?;
    if !project.is_dir() || !model.is_file() {
        return Err("project directory and model file required".into());
    }
    async fn call(
        pipe: &str,
        command: Command,
    ) -> Result<ResponseData, Box<dyn std::error::Error>> {
        let request = Request {
            id: uuid::Uuid::new_v4().to_string(),
            command,
        };
        Ok(transport::request(pipe, &request)
            .await?
            .result
            .map_err(std::io::Error::other)?)
    }
    let project = match call(
        &pipe,
        Command::CreateProject {
            name: "로컬 추론 검증".into(),
            path: project.to_string_lossy().into_owned(),
        },
    )
    .await?
    {
        ResponseData::Project(project) => project,
        _ => return Err("invalid create project response".into()),
    };
    call(
        &pipe,
        Command::ConfigureModel {
            project_id: project.id.clone(),
            provider: "local".into(),
            model: model.to_string_lossy().into_owned(),
            capabilities: ModelCapabilities {
                streaming: true,
                tools: false,
                context_tokens: Some(1152),
            },
        },
    )
    .await?;
    println!(
        "{}",
        serde_json::json!({"project_id":project.id, "pipe":pipe})
    );
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    std::process::exit(1);
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_local_pipe_and_absolute_paths() {
        let good = vec![
            r"\\.\pipe\magi-isolated".into(),
            "C:/temp/project".into(),
            "C:/model.gguf".into(),
        ];
        assert!(parse(&good).is_ok());
        assert!(parse(&good[..2]).is_err());
        let mut bad = good.clone();
        bad[0] = r"\\remote\pipe\x".into();
        assert!(parse(&bad).is_err());
        let mut bad = good;
        bad[2] = "relative.gguf".into();
        assert!(parse(&bad).is_err());
    }
}
