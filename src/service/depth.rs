//! 7段階思考深度（Lv.1〜Lv.7）共通システムプロンプト変換

use crate::error::{SupervisorError, SupervisorResult};

/// 思考深度レベル（1〜7）を検証し、共通システムプロンプトを返す
///
/// Phase 0〜1 ではモデル固有の think 制御を行わず、共通プロンプトで回答方針を誘導する。
pub fn resolve_system_prompt(depth: u8) -> SupervisorResult<&'static str> {
    match depth {
        1 => Ok("簡潔かつ直接的に要点のみを回答してください。前置きや余分な説明は省いてください。"),
        2 => Ok("要点を整理し、分かりやすく簡潔に回答してください。"),
        3 => Ok("標準的な粒度で、根拠や手順を適度に補いながら丁寧に回答してください。"),
        4 => Ok("論理的な順序で前提と結論を整理し、具体的な理由を含めて回答してください。"),
        5 => Ok("多角的な視点から検討し、前提条件・注意点・代替案も含めて詳細に回答してください。"),
        6 => Ok("問題を深く分解して仮説と反証を検証し、エッジケースやリスクまで網羅して回答してください。"),
        7 => Ok("あらゆる前提を疑い、段階的な検証・反例の検討・自己レビューを徹底した上で、最も精度の高い最終結論を詳細に提示してください。"),
        _ => Err(SupervisorError::Validation(format!(
            "思考深度は 1〜7 の範囲で指定してください（指定値: {depth}）"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 思考深度1から7がすべて有効であること() {
        for level in 1..=7 {
            let res = resolve_system_prompt(level);
            assert!(res.is_ok(), "level {level} should be ok");
            if let Ok(prompt) = res {
                assert!(!prompt.is_empty());
            }
        }
    }

    #[test]
    fn 範囲外の思考深度はエラーになること() {
        assert!(resolve_system_prompt(0).is_err());
        assert!(resolve_system_prompt(8).is_err());
    }
}
