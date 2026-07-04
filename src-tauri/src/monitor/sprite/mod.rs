// =====================================================================
//  sprite/mod.rs
//  ---------------------------------------------------------------------
//  桌宠角色子系统：精灵图加载 + 角色状态机 + 帧动画。
//
//  - character：Character trait + CharacterBrain（情绪/动作大脑）
//  - sheet：    SpriteSheet（PNG → GDI HBITMAP + 帧切分）
//  - characters：具体角色实现（如 ranger）
// =====================================================================

pub mod character;
pub mod characters;
pub mod sheet;
