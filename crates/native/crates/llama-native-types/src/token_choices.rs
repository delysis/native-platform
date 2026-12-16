use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenChoicesRequest {
    pub request_id: String,
    pub prompt: String,
    pub path: Vec<i32>,
    pub single_line: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct TokenChoice {
    pub token_id: i32,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TokenChoicesOutput {
    pub request_id: String,
    pub choices: Vec<TokenChoice>,
    pub prompt_tokens: usize,
    pub prefill_tokens: usize,
    pub checkpoint_reused: bool,
}
