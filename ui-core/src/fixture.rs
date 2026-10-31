//! 本作协议合成夹具：字段形状与 stella.saves.data 的真实回包一致。
//!
//! 这不是本作真机抓包；真机账号、蓝牙与写回验收不能以它替代。
//! 使用真实的本作资源包 ID，验证双层 JSON 解包、槽位展示与未安装徽章。
pub const BAND_SAVES_FIXTURE: &str = r#"{
  "type": "stella.saves.data",
  "requestId": "saves-cafestella-fixture",
  "seq": 0,
  "total": 1,
  "last": true,
  "data": "{\"autoSave\":{\"storyId\":\"cafestella\",\"chapter\":0,\"chapterTitle\":\"共通线 · 本章资源\",\"packId\":\"共通线\",\"packScene\":23,\"currentDialogue\":0,\"currentScene\":23,\"savedAt\":1789196000769,\"choice\":[],\"routeState\":{},\"settings\":{\"textSpeed\":25,\"textSize\":22,\"autoPlaySpeed\":\"medium\"}},\"slots\":3,\"saves\":[{\"storyId\":\"cafestella\",\"chapter\":0,\"chapterTitle\":\"共通线 · 本章资源\",\"packId\":\"共通线\",\"packScene\":1,\"currentDialogue\":2,\"currentScene\":1,\"savedAt\":1789195631509,\"choice\":[],\"routeState\":{},\"settings\":{\"textSpeed\":25,\"textSize\":22,\"autoPlaySpeed\":\"medium\"}},{\"storyId\":\"cafestella\",\"chapter\":0,\"chapterTitle\":\"共通线 · 本章资源\",\"packId\":\"共通线\",\"packScene\":4,\"currentDialogue\":0,\"currentScene\":4,\"savedAt\":1789195982418,\"choice\":[],\"routeState\":{},\"settings\":{\"textSpeed\":25,\"textSize\":22,\"autoPlaySpeed\":\"medium\"}},{\"storyId\":\"cafestella\",\"chapter\":0,\"chapterTitle\":\"共通线 · 本章资源\",\"packId\":\"共通线\",\"packScene\":26,\"currentDialogue\":0,\"currentScene\":26,\"savedAt\":1789196006924,\"choice\":[],\"routeState\":{},\"settings\":{\"textSpeed\":25,\"textSize\":22,\"autoPlaySpeed\":\"medium\"}}]}"
}"#;
