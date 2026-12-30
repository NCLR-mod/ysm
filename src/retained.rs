//! Retain static cube faces in the native renderer. Flat chunks preserve the
//! original bone/face order, texture detail and animation. A bone whose world
//! transform cannot be represented by native TRS (shear/zero-axis) uses the
//! exact old quad path, never a lossy approximation.
use crate::{geo::Model,math::Affine};
use mod_api::{BlockEntityDrawContext,ClientHost,Identifier,KeptModel,ModelPart,ModelPolygon,ModelVertex,PartOverride,PartPose};
use std::sync::Mutex;
const MAX_FACES:usize=2048;
const MAX_BONES:usize=32;
const MAX_TOTAL:usize=65536;
const MAX_CHUNKS:usize=240;
#[derive(Clone)]
struct Chunk{start:usize,end:usize,bones:Vec<usize>,faces:usize,handle:Option<KeptModel>,id:Option<Identifier>}
struct Cache{id:String,mirror:bool,bones:usize,next:usize,kept_faces:usize,chunks:Vec<Chunk>}
static CACHE:Mutex<Option<Cache>>=Mutex::new(None);
fn clear(host:&mut dyn ClientHost,cache:&mut Option<Cache>){
 if let Some(c)=cache.take(){for ch in c.chunks{if let Some(id)=ch.id{let _=host.free_model(&id);}}}
}
pub fn invalidate(host:&mut dyn ClientHost,id:&str){
 let mut c=CACHE.lock().unwrap_or_else(|e|e.into_inner());if c.as_ref().is_some_and(|c|c.id==id){clear(host,&mut c)}
}
pub fn clear_all(host:&mut dyn ClientHost){clear(host,&mut CACHE.lock().unwrap_or_else(|e|e.into_inner()));}
fn faces(model:&Model,i:usize)->usize{
 let b=&model.bones[i];if b.never_render{0}else{b.cubes.iter().map(|c|c.quads.len()).sum()}
}
fn chunk_end(model:&Model,start:usize)->(usize,usize){
 let mut end=start;let mut n=0usize;
 while end<model.bones.len()&&end-start<MAX_BONES{
  let f=faces(model,end);
  if end>start&&n.saturating_add(f)>MAX_FACES{break}
  n=n.saturating_add(f);end+=1;
  if n>=MAX_FACES{break}
 }
 (end,n)
}
fn polygons(model:&Model,index:usize,mirror:bool)->Option<Vec<ModelPolygon>>{
 let b=&model.bones[index];
 let mut out=Vec::with_capacity(faces(model,index));
 for c in &b.cubes{
  let local=c.matrix();
  for q in &c.quads{
   let mut u0=q.uv[0];let mut u1=q.uv[2];
   if q.mirror&&mirror{
    // The previous mirrored sprite is the horizontal flip of the same
    // pixels. Reverse U to sample the same texels from the unflipped skin.
    // Out-of-range UVs may sample atlas padding; keep their original path.
    if !(0.0..=1.0).contains(&u0)||!(0.0..=1.0).contains(&u1){return None}
    u0=1.0-u0;u1=1.0-u1;
   }
   let corners=[q.corners[1],q.corners[2],q.corners[3],q.corners[0]]
      .map(|v|local.point(v).map(|x|x*16.0));
   let uv=[[u0,q.uv[1]],[u0,q.uv[3]],[u1,q.uv[3]],[u1,q.uv[1]]];
   if !corners.iter().flatten().chain(uv.iter().flatten()).all(|v|v.is_finite()){return None}
   let vertices=std::array::from_fn(|i|ModelVertex::new(corners[i],uv[i][0],uv[i][1]));
   // Kept-model backend calculates the normal from the transformed corners,
   // exactly as the legacy quad renderer does; keep a finite outward normal.
   let e=std::array::from_fn(|i|corners[1][i]-corners[0][i]);
   let f=std::array::from_fn(|i|corners[2][i]-corners[0][i]);
   let normal=cross(e,f);let len=dot(normal,normal).sqrt();
   let normal=if len>0.0&&len.is_finite(){normal.map(|v|v/len)}else{[0.,1.,0.]};
   out.push(ModelPolygon::new(vertices,normal));
  }
 }
 Some(out)
}
fn bake(model:&Model,start:usize,end:usize,mirror:bool)->Option<(ModelPart,Vec<usize>)>{
 let mut children=Vec::new();let mut indices=Vec::new();
 for i in start..end{
  if faces(model,i)==0{continue}
  let polys=polygons(model,i,mirror)?;
  if polys.is_empty(){continue}
  children.push((format!("b{i}"),ModelPart::new(polys,vec![],PartPose::ZERO)));indices.push(i);
 }
 Some((ModelPart::new(vec![],children,PartPose::ZERO),indices))
}
/// One bounded chunk per world tick, only for the active model. Free old
/// handles on replacement; no retained geometry for the whole model catalog.
pub fn maintain(host:&mut dyn ClientHost,id:&str,model:&Model,mirror:bool){
 let mut guard=CACHE.lock().unwrap_or_else(|e|e.into_inner());
 if guard.as_ref().is_none_or(|c|c.id!=id||c.mirror!=mirror||c.bones!=model.bones.len()){
  clear(host,&mut guard);
  *guard=Some(Cache{id:id.to_owned(),mirror,bones:model.bones.len(),next:0,kept_faces:0,chunks:Vec::new()});
 }
 let c=guard.as_mut().unwrap();
 if c.next>=c.bones||c.chunks.len()>=MAX_CHUNKS{return}
 let start=c.next;let (end,n)=chunk_end(model,start);c.next=end;
 let mut chunk=Chunk{start,end,bones:Vec::new(),faces:n,handle:None,id:None};
 if n>0&&n<=MAX_FACES&&c.kept_faces.saturating_add(n)<=MAX_TOTAL{
  if let Some((tree,bones))=bake(model,start,end,mirror){
   if let Ok(id)=Identifier::parse(&format!("ysm:retained/{}",c.chunks.len())){
    match host.keep_model(&id,&tree){
     Ok(handle) if handle.parts as usize==bones.len()+1=>{chunk.handle=Some(handle);chunk.bones=bones;chunk.id=Some(id);c.kept_faces+=n;},
     Ok(_)=>{let _=host.free_model(&id);},
     Err(error)=>log::warn!("ysm: retained mesh chunk {} unsupported: {error:?}",c.chunks.len()),
    }
   }
  }
 }
 c.chunks.push(chunk);
}
pub fn stats()->(usize,usize,usize){
 let c=CACHE.lock().unwrap_or_else(|e|e.into_inner());c.as_ref().map_or((0,0,0),|c|(c.chunks.iter().filter(|x|x.handle.is_some()).count(),c.kept_faces,c.next))
}
fn dot(a:[f32;3],b:[f32;3])->f32{a[0]*b[0]+a[1]*b[1]+a[2]*b[2]}
fn cross(a:[f32;3],b:[f32;3])->[f32;3]{[a[1]*b[2]-a[2]*b[1],a[2]*b[0]-a[0]*b[2],a[0]*b[1]-a[1]*b[0]]}
fn reconstruct(p:PartPose)->Affine{
 Affine::translate(p.x/16.,p.y/16.,p.z/16.)
  .mul(&Affine::rotate_z(p.z_rot)).mul(&Affine::rotate_y(p.y_rot)).mul(&Affine::rotate_x(p.x_rot))
  .mul(&Affine::scale(p.x_scale,p.y_scale,p.z_scale))
}
/// Strict TRS fit. Do not approximate sheared/flattened poses. Verify the
/// reconstructed affine before allowing a native part override.
fn trs(m:&Affine)->Option<PartPose>{
 if !m.0.iter().flatten().all(|n|n.is_finite()){return None}
 let mut cols:[[f32;3];3]=std::array::from_fn(|j|std::array::from_fn(|i|m.0[i][j]));
 let mut s=cols.map(|c|dot(c,c).sqrt());
 if s.iter().any(|v|!v.is_finite()||*v<1e-6){return None}
 for j in 0..3{cols[j]=cols[j].map(|v|v/s[j]);}
 if dot(cols[0],cols[1]).abs()>2e-5||dot(cols[0],cols[2]).abs()>2e-5||dot(cols[1],cols[2]).abs()>2e-5{return None}
 if dot(cross(cols[0],cols[1]),cols[2])<0.0{s[0]=-s[0];cols[0]=cols[0].map(|v|-v);}
 let sy=(-cols[0][2]).clamp(-1.,1.);
 let cy=cols[0][0].hypot(cols[0][1]);
 let y=sy.atan2(cy);
 let (x,z)=if cy>1e-5{(cols[1][2].atan2(cols[2][2]),cols[0][1].atan2(cols[0][0]))}
           else{(0.,(-cols[1][0]).atan2(cols[1][1]))};
 let p=PartPose::from_array([m.0[0][3]*16.,m.0[1][3]*16.,m.0[2][3]*16.,x,y,z,s[0],s[1],s[2]]);
 if !p.is_finite(){return None}
 let rebuilt=reconstruct(p);
 m.0.iter().flatten().zip(rebuilt.0.iter().flatten()).all(|(a,b)|(a-b).abs()<=2e-5*a.abs().max(1.)).then_some(p)
}
/// Process cached chunks in original bone order; return the first unbaked
/// index so callers draw the remainder using the existing quad renderer.
#[allow(clippy::too_many_arguments)]
pub fn draw_prefix(id:&str,model:&Model,world:&[Affine],visible:&[bool],sprite:&str,mirror:Option<&str>,draw:&mut dyn BlockEntityDrawContext,
 allowed:Option<&[bool]>,blocked:Option<&[bool]>)->usize{
 let guard=CACHE.lock().unwrap_or_else(|e|e.into_inner());
 let Some(c)=guard.as_ref().filter(|c|c.id==id&&c.bones==model.bones.len()&&c.mirror==mirror.is_some())else{return 0};
 let show=|i:usize|visible.get(i).copied().unwrap_or(true)&&allowed.is_none_or(|a|a[i])&&blocked.is_none_or(|b|!b[i]);
 for ch in &c.chunks{
  if ch.faces==0{continue}
  let mut ok=false;
  if let Some(handle)=ch.handle{
   let mut poses=Vec::with_capacity(ch.bones.len());
   let mut any=false;let mut representable=true;
   for (j,&i) in ch.bones.iter().enumerate(){
    let visible=show(i);any|=visible;
    let pose=if visible{world.get(i).and_then(trs)}else{Some(PartPose::ZERO)};
    let Some(pose)=pose else{representable=false;break};
    poses.push(PartOverride::new(j as u32+1,pose,visible));
   }
   if representable{
    if !any{ok=true}else{
     draw.push();draw.translate([0.,0.01,0.]);draw.scale([-model.height_scale,model.width_scale,-model.height_scale]);
     ok=draw.kept_model(handle,&poses,sprite,0x00ff_ffff);
     draw.pop();
    }
   }
  }
  if !ok{crate::render::draw_bone_range(model,world,visible,sprite,mirror,draw,allowed,blocked,ch.start..ch.end);}
 }
 c.next
}
#[test]fn trs_roundtrip_and_reject_shear(){
 let m=Affine::translate(1.,-0.5,3.).mul(&Affine::rotate_z(1.2)).mul(&Affine::rotate_y(0.4)).mul(&Affine::rotate_x(-0.8)).mul(&Affine::scale(-2.,3.,0.5));
 let got=trs(&m).unwrap();let r=reconstruct(got);assert!(m.0.iter().flatten().zip(r.0.iter().flatten()).all(|(a,b)|(a-b).abs()<1e-5));
 for y in [std::f32::consts::FRAC_PI_2,-std::f32::consts::FRAC_PI_2]{
  let m=Affine::rotate_z(0.9).mul(&Affine::rotate_y(y)).mul(&Affine::rotate_x(1.3));
  let r=reconstruct(trs(&m).unwrap());
  assert!(m.0.iter().flatten().zip(r.0.iter().flatten()).all(|(a,b)|(a-b).abs()<1e-5));
 }
 let shear=Affine::scale(2.,1.,1.).mul(&Affine::rotate_z(0.5));
 assert!(trs(&shear).is_none());assert!(trs(&Affine::scale(0.,1.,1.)).is_none());
}

#[test]
#[ignore = "optional local authorized fixtures"]
fn sample_rig_retained_geometry_matches_legacy(){
 use crate::{render,anim::AnimFile,controller::ControllerFile,molang::Vars,physics::PhysicsBank};
 fn scan(dir:&std::path::Path,out:&mut Vec<std::path::PathBuf>){
  for ent in std::fs::read_dir(dir).unwrap().flatten(){
   let path=ent.path();if ent.file_type().unwrap().is_dir(){scan(&path,out)}
   else if path.file_name().is_some_and(|n|n=="main.json"){out.push(path);}
  }
 }
 let root=std::env::var_os("YSM_SAMPLE_MODEL_ROOT").unwrap();let mut files=Vec::new();scan(std::path::Path::new(&root),&mut files);
 assert!(!files.is_empty());
 let mut total_old=0usize;let mut total_new=0usize;let mut total_native=0usize;let mut max_old=0usize;let mut max_new=0usize;
 let mut checked_vertices=0usize;let mut worst:f32=0.;
 for file in &files{
  let text=std::fs::read_to_string(file).unwrap();let model=crate::geo::parse(text.trim_start_matches(char::from_u32(0xfeff).unwrap())).unwrap();
  let a=AnimFile::default();let c=ControllerFile::default();let mut mem=render::AnimMemory::default();
  let mut phy=PhysicsBank::default();let mut p=render::PoseInput{walk_speed:1.,..Default::default()};
  let values=render::base_vars(&p,0.);let mut vars=Vars::new(&values);let _=render::choose(&a,&c,&mut mem,&p,&mut vars,0.);
  p.age=6.6;p.walk_position=6.6;let values=render::base_vars(&p,6.6);let mut vars=Vars::new(&values);
  let layers=render::choose(&a,&c,&mut mem,&p,&mut vars,6.6);
  let (world,visible,_)=render::bone_matrices(&model,&layers,&p,&mut phy);
  let mut old=0usize;let mut new=0usize;let mut native=0usize;let mut start=0usize;let mut kept_faces=0usize;
  while start<model.bones.len(){
   let (end,n)=chunk_end(&model,start);
   let shown:Vec<_>=(start..end).filter(|&i|visible[i]&&faces(&model,i)>0).collect();
   let drawn:usize=shown.iter().map(|&i|faces(&model,i)).sum();old+=drawn;
   if shown.is_empty(){start=end;continue}
   let fitted=n<=MAX_FACES&&kept_faces+n<=MAX_TOTAL&&bake(&model,start,end,model.uses_mirror).is_some()&&shown.iter().all(|&i|trs(&world[i]).is_some());
   if !fitted{println!("fallback range {}..{} faces {} visible {} oversized {} bake {} shear {}",start,end,n,drawn,n>MAX_FACES,bake(&model,start,end,model.uses_mirror).is_none(),shown.iter().any(|&i|trs(&world[i]).is_none()));new+=drawn;start=end;continue}
   kept_faces+=n;new+=5;native+=drawn;
   for &i in &shown{
    let baked=polygons(&model,i,model.uses_mirror).unwrap();let p=trs(&world[i]).unwrap();let actual=reconstruct(p);
    let mut j=0;
    for cube in &model.bones[i].cubes{
     let legacy=world[i].mul(&cube.matrix());
     for q in &cube.quads{
      let poly=&baked[j];j+=1;
      let ordered=[q.corners[1],q.corners[2],q.corners[3],q.corners[0]];
      for k in 0..4{
       let exp=render::frame_point(&model,legacy.point(ordered[k]));
       let got=render::frame_point(&model,actual.point(poly.vertices[k].pos.map(|v|v/16.)));
       for d in 0..3{worst=worst.max((exp[d]-got[d]).abs());}
       assert!((0..3).all(|d|(exp[d]-got[d]).abs()<0.0002),"retained vertex diverges");
       let u=if k<2{q.uv[0]}else{q.uv[2]};let v=if k==0||k==3{q.uv[1]}else{q.uv[3]};
       let mapped=if q.mirror&&model.uses_mirror{1.-u}else{u};
       assert!((poly.vertices[k].u-mapped).abs()<1e-6&&(poly.vertices[k].v-v).abs()<1e-6);
       checked_vertices+=1;
      }
     }
    }
    assert_eq!(j,baked.len());
   }
   start=end;
  }
  total_old+=old;total_new+=new;total_native+=native;
  if old>max_old{max_old=old;max_new=new;}
  println!("fixture faces {old}, retained {native}, draw/pose calls {new}");
 }
 println!("{} fixtures: same {} vertices, max error {:.8}; per-frame aggregate old {} calls, retained path {} calls, native {} faces; largest model {} -> {} calls",files.len(),checked_vertices,worst,total_old,total_new,total_native,max_old,max_new);
 assert!(total_new<total_old/4);assert!(checked_vertices>0);
}

#[test]fn exact_draw_dispatch_masks_and_atomic_refusal(){
 #[derive(Default)]struct Draw{push:usize,pop:usize,kept:usize,quad:usize,accept:bool,vis:Vec<bool>}
 impl BlockEntityDrawContext for Draw{
  fn push(&mut self){self.push+=1}fn pop(&mut self){self.pop+=1}
  fn translate(&mut self,_:[f32;3]){}fn scale(&mut self,_:[f32;3]){}
  fn kept_model(&mut self,_:KeptModel,p:&[PartOverride],_:&str,_:u32)->bool{self.kept+=1;self.vis=p.iter().map(|v|v.visible).collect();self.accept}
  fn quad(&mut self,_:&str,_:[[f32;3];4],_:[f32;4],_:u32)->bool{self.quad+=1;true}
 }
 let m=crate::geo::parse(r#"{"format_version":"1.12.0","minecraft:geometry":[{"description":{"identifier":"geometry.test","texture_width":64,"texture_height":64},"bones":[{"name":"a","pivot":[0,0,0],"cubes":[{"origin":[0,0,0],"size":[2,3,4],"uv":[0,0]}]},{"name":"b","pivot":[0,0,0],"cubes":[{"origin":[2,0,0],"size":[2,3,4],"uv":[0,0]}]}]}]}"#).unwrap();
 assert_eq!(m.bones.len(),2);let first=faces(&m,0);let second=faces(&m,1);assert!(first>0&&second>0);
 let make=||Cache{id:"test".into(),mirror:false,bones:2,next:2,kept_faces:first+second,chunks:vec![Chunk{start:0,end:2,bones:vec![0,1],faces:first+second,handle:Some(KeptModel::new(1,3)),id:None}]};
 *CACHE.lock().unwrap()=Some(make());
 let w=[Affine::IDENTITY;2];let v=[true,true];
 // Even if an experimental cache exists, the production entry point now
 // always uses the original drawing path. Test the dormant implementation
 // separately so future experiments can still reuse its correctness tests.
 let mut legacy=Draw{accept:true,..Default::default()};
 crate::render::draw_world("test",&m,&w,&v,"sprite",None,&mut legacy,Some(&[1]),None);
 assert_eq!((legacy.kept,legacy.quad,legacy.push,legacy.pop),(0,second,0,0));
 let experimental=|world:&[Affine],visible:&[bool],draw:&mut Draw,subtree:Option<&[usize]>,hidden:Option<&[usize]>|{
  let allowed=subtree.map(|roots|crate::render::subtree_mask(&m,roots));
  let blocked=hidden.map(|roots|crate::render::subtree_mask(&m,roots));
  let end=draw_prefix("test",&m,world,visible,"sprite",None,draw,allowed.as_deref(),blocked.as_deref());
  crate::render::draw_bone_range(&m,world,visible,"sprite",None,draw,allowed.as_deref(),blocked.as_deref(),end..m.bones.len());
 };

 let mut d=Draw{accept:true,..Default::default()};
 experimental(&w,&v,&mut d,Some(&[1]),None);
 assert_eq!((d.kept,d.quad,d.push,d.pop),(1,0,1,1));assert_eq!(d.vis,vec![false,true]);
 let mut d=Draw{accept:false,..Default::default()};
 experimental(&w,&v,&mut d,None,Some(&[0]));
 assert_eq!((d.kept,d.quad,d.push,d.pop),(1,second,1,1));
 let mut d=Draw{accept:true,..Default::default()};
 experimental(&w,&[false,false],&mut d,None,None);
 assert_eq!((d.kept,d.quad),(0,0));
 let mut d=Draw{accept:true,..Default::default()};
 let shear=Affine::scale(2.,1.,1.).mul(&Affine::rotate_z(0.5));
 experimental(&[Affine::IDENTITY,shear],&v,&mut d,None,None);
 assert_eq!((d.kept,d.quad),(0,first+second));
 *CACHE.lock().unwrap()=None;
}
