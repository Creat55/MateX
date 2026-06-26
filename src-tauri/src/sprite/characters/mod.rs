// =====================================================================
//  sprite/characters/mod.rs
//  ---------------------------------------------------------------------
//  角色工厂：按名称字符串创建对应的角色实例。
// =====================================================================

use windows::Win32::Graphics::Gdi::HDC;

use crate::{error::AppError, sprite::character::Character};

mod ranger;

use anyhow::Result;
/// 角色工厂。
pub struct CharacterManager;

impl CharacterManager {
    /// 按名称加载角色。
    /// 目前只有 "ranger"。
    pub fn load(name: &str, ref_hdc: HDC) -> Result<Box<dyn Character>,AppError> {
        match name {
            "ranger" => match ranger::RangerCharacter::load(ref_hdc) {
                Ok(c) => Ok(Box::new(c)),
                Err(_) => Err(AppError::StartupFailed { context: format!("加载人物 \"{name}\" 失败").to_string() }),
            },
            _ => {
                // 回退到 ranger
                match ranger::RangerCharacter::load(ref_hdc) {
                    Ok(c) => Ok(Box::new(c)),
                    Err(_) => Err(AppError::StartupFailed { context: "加载默认人物失败".to_string() }),
                }
            }
        }
    }
}
