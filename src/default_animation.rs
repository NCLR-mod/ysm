//! Original YSM default animation fallback. The asset manifest identifies
//! the default model as CC0. Keep one shared parsed bank, not a clone per
//! imported model; names actually supplied by that model always win.
use crate::anim::{self,AnimFile,Animation};
use std::sync::OnceLock;
static DEFAULT:OnceLock<AnimFile>=OnceLock::new();
pub fn bank()->&'static AnimFile{
 DEFAULT.get_or_init(||{
  let mut result=AnimFile::default();
  for text in [crate::default_animation_data::MAIN,crate::default_animation_data::ARM]{
   match anim::parse(text){
    Ok(parsed)=>for (name,clip) in parsed.animations{
     // Blockbench's default files also contain named Chinese section headers.
     // They are not animation selectors and must not become fallback clips.
     if name.is_ascii(){result.animations.entry(name).or_insert(clip);}
    },
    Err(error)=>log::error!("ysm: bundled CC0 default animation parse failed: {error}"),
   }
  }
  result
 })
}
pub fn get(name:&str)->Option<&'static Animation>{bank().get(name)}
pub fn warm(){let _=bank();}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]fn pinned_default_model_is_cc0_and_contains_standard_clips(){
  let meta:serde_json::Value=serde_json::from_str(crate::default_animation_data::MANIFEST).unwrap();
  assert_eq!(meta["metadata"]["license"]["type"],"CC 0");
  let b=bank();assert!(b.animations.len()>=95,"{}",b.animations.len());
  for name in ["idle","walk","run","jump","swim","sleep","death","parallel0","pre_parallel1","hold_mainhand:sword","use_mainhand:bow","swing:sword"]{
   assert!(b.get(name).is_some_and(|a|!a.bones.is_empty()),"{name}");
  }
  assert!(std::ptr::eq(bank(),b));
 }
}
