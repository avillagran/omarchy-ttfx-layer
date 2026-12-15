//! Gate GPU explícito, sin Wayland/desktop. No se ejecuta en suite normal.
use super::*;
use std::ffi::CStr;
type Handle=*mut c_void;
#[link(name="EGL")]
extern "C" {
    fn eglGetPlatformDisplay(platform:u32,native:Handle,attrs:*const isize)->Handle;
    fn eglInitialize(display:Handle,major:*mut i32,minor:*mut i32)->u32;
    fn eglBindAPI(api:u32)->u32;
    fn eglChooseConfig(display:Handle,attrs:*const i32,config:*mut Handle,count:i32,n:*mut i32)->u32;
    fn eglCreatePbufferSurface(display:Handle,config:Handle,attrs:*const i32)->Handle;
    fn eglCreateContext(display:Handle,config:Handle,share:Handle,attrs:*const i32)->Handle;
    fn eglMakeCurrent(display:Handle,draw:Handle,read:Handle,ctx:Handle)->u32;
    fn eglDestroyContext(display:Handle,ctx:Handle)->u32;
    fn eglDestroySurface(display:Handle,surface:Handle)->u32;
    fn eglTerminate(display:Handle)->u32;
}
struct Sandbox {display:Handle,surface:Handle,context:Handle,config:Handle}
impl Sandbox {
    unsafe fn new()->Self {
        let display=eglGetPlatformDisplay(0x31DD,std::ptr::null_mut(),std::ptr::null());
        assert!(!display.is_null(),"EGL surfaceless no disponible");
        let(mut major,mut minor)=(0,0);
        assert_ne!(eglInitialize(display,&mut major,&mut minor),0,"eglInitialize falló");
        assert_ne!(eglBindAPI(0x30A0),0);
        let attrs=[0x3033,1,0x3040,0x40,0x3024,8,0x3023,8,0x3022,8,0x3021,8,0x3038];
        let mut config=std::ptr::null_mut();let mut count=0;
        assert_ne!(eglChooseConfig(display,attrs.as_ptr(),&mut config,1,&mut count),0);
        assert!(count>0,"Sin config GLES3/pbufferRGBA8");
        let surface=eglCreatePbufferSurface(display,config,[0x3057,2560,0x3056,1600,0x3038].as_ptr());
        assert!(!surface.is_null());
        let context=eglCreateContext(display,config,std::ptr::null_mut(),[0x3098,3,0x3038].as_ptr());
        assert!(!context.is_null());
        assert_ne!(eglMakeCurrent(display,surface,surface,context),0);
        load_gl();
        let renderer=gl::GetString(gl::RENDERER);
        assert!(!renderer.is_null());
        eprintln!("GPU equivalence renderer: {}",CStr::from_ptr(renderer.cast()).to_string_lossy());
        Self{display,surface,context,config}
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {unsafe {
        eglMakeCurrent(self.display,std::ptr::null_mut(),std::ptr::null_mut(),std::ptr::null_mut());
        eglDestroyContext(self.display,self.context);eglDestroySurface(self.display,self.surface);eglTerminate(self.display);
    }}
}
fn assert_pixels_equal(a:&[Vec<u8>],b:&[Vec<u8>],label:&str) {
    assert_eq!(a.len(),b.len(),"cantidad de frames {label}");
    for (frame,(a,b)) in a.iter().zip(b).enumerate() {
        assert_eq!(a.len(),b.len(),"tamaño RGBA frame{frame} {label}");
        if let Some(byte)=a.iter().zip(b).position(|(a,b)|a!=b) {
            let first=byte/4*4;let end=(first+4).min(a.len());
            panic!("{label}: frame{frame} byte{byte}, RGBA ref={:?} candidato={:?}",&a[first..end],&b[first..end]);
        }
    }
}
unsafe fn frames(profile:RenderProfile)->(Vec<Vec<u8>>,Vec<[usize;2]>) {let(a,b,_)=frames_timing(profile,false);(a,b)}
unsafe fn frames_timing(profile:RenderProfile,timing:bool)->(Vec<Vec<u8>>,Vec<[usize;2]>,Vec<serde_json::Value>) {
    let mut pipeline=GpuPipeline::with_profile(true,profile).unwrap();
    if timing{pipeline.enable_timing();}
    let mut timer_events=vec![];
    let mut grid=GpuGrid::with_profile(20,20,8.,profile);
    let cells:Vec<DirectCell>=(0..400).map(|i|DirectCell::new(
        i%20,i/20,char::from_u32(0x100+i as u32).unwrap(),
        ((i%251)as u8,77,180),if i%3==0{Some((19,38,57))}else{None},
        [0,1,2,3,4,64,67,71,32,128][i%10],
    )).collect();
    let mut snapshots=vec![];let mut uploads=vec![];
    gl::ClearColor(0.,0.,0.,0.);gl::Clear(gl::COLOR_BUFFER_BIT);
    for step in 0..9 {
        let(w,h)=if step<7{(320,240)}else{(321,241)};
        gl::Viewport(0,0,w,h);grid.set_size(w,h,1.);
        let mut frame=cells.clone();
        if step>=1 {frame[0].color=(250,2,3);}
        if step>=2 {frame[399].ch=frame[0].ch;let a0=frame[0].attrs();frame[399].set_attrs(a0);}
        if step>=3 {frame[0].set_background(Some((9,8,7)));}
        if step==5 {frame.clear();}
        if step==6 {grid.reset_atlas();}
        grid.fill(&frame).unwrap();
        // Mantener la ruta damage aunque no se optimiza el repintado en este gate.
        let _=grid.damage_tiles();
        pipeline.draw(&mut grid,true,step%2==0,None);
        uploads.push(pipeline.last_cell_upload_bytes());
        timer_events.extend(pipeline.take_timing_events());
        let mut pixels=vec![0;w as usize*h as usize*4];
        gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());
        assert_eq!(gl::GetError(),gl::NO_ERROR,"GL error step {step}");
        snapshots.push(pixels);
    }
    timer_events.extend(pipeline.finish_timing());
    (snapshots,uploads,timer_events)
}
#[test]
#[ignore="combined profiles: exact normalized RGBA, Unicode/styles/high slots, erase/reset/resize"]
fn optimized_profiles_match_reference_pixels() {unsafe {
    let _context=Sandbox::new();
    let(a,uploads)=frames(RenderProfile::Reference);
    for profile in [RenderProfile::Clipped,RenderProfile::Axis] {
        let(b,sent)=frames(profile);
        assert_pixels_equal(&a,&b,profile.name());assert_eq!(uploads,sent);
    }
}}

unsafe fn seam_frames(profile:RenderProfile,force_fallback:bool)->Vec<Vec<u8>> {
    let mut snapshots=vec![];
    for (cols,rows,w,h) in [(237,61,2560,1600),(237,61,509,337),(80,24,17,13),(1,1,97,59),(80,24,511,383)] {
        let mut pipeline=GpuPipeline::with_profile(true,profile).unwrap();
        let mut grid=GpuGrid::with_profile(cols,rows,8.,profile);grid.set_size(w,h,1.);
        let glyphs=['A','█','あ',' ','_','界','M'];
        let mut cells:Vec<DirectCell>=(0..cols*rows).map(|i|DirectCell::new(
            i%cols,i/cols,glyphs[i%glyphs.len()],((i%255)as u8,120,220),
            if i%3==0{Some((30,60,90))}else{None},if i%5==0{4}else{0},
        )).collect();
        gl::Viewport(0,0,w,h);gl::ClearColor(0.,0.,0.,0.);gl::Clear(gl::COLOR_BUFFER_BIT);
        for step in 0..3 {
            if step==1 {cells[0].color=(250,0,1);}
            if step==2 {let i=cells.len()/2;cells[i].ch='█';cells[i].set_background(None);}
            grid.fill(&cells).unwrap();
            let damage=grid.damage();
            let opaque=step!=2;
            pipeline.draw(&mut grid,true,opaque,damage.as_deref());
            if force_fallback {
                // Ejercitar el programa B con fallback fullscreen explícito.
                gl::UseProgram(pipeline.program);gl::Uniform1i(pipeline.u_cells_mode,0);
                gl::BindVertexArray(pipeline.vao);gl::DrawArrays(gl::TRIANGLES,0,3);gl::BindVertexArray(0);
            }
            assert_eq!(gl::GetError(),gl::NO_ERROR);
            let mut pixels=vec![0;w as usize*h as usize*4];
            gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());
            assert_eq!(gl::GetError(),gl::NO_ERROR);snapshots.push(pixels);
        }
    }
    snapshots
}
#[test]
#[ignore="combined profiles: exact cell boundaries, subpixel grids, alpha and shader fallback"]
fn optimized_profiles_preserve_seams_and_clipped_fallback() {unsafe {
    let _context=Sandbox::new();
    let baseline=seam_frames(RenderProfile::Reference,false);
    for profile in [RenderProfile::Clipped,RenderProfile::Axis] {
        assert_pixels_equal(&baseline,&seam_frames(profile,false),profile.name());
    }
    let fallback=seam_frames(RenderProfile::Clipped,true);
    for i in (0..baseline.len()).step_by(3) {assert_pixels_equal(std::slice::from_ref(&baseline[i]),std::slice::from_ref(&fallback[i]),"clipped shader reference fallback");}
}}

/// Buffers previos coherentes: sólo se altera contenido cuya celda entera está
/// incluida en el clip. El full redraw sirve de oráculo también fuera del daño.
unsafe fn coherent_clips(profile:RenderProfile,full_redraw:bool)->(Vec<Vec<u8>>,u64) {
    let mut snapshots=vec![];let mut vertices=0;
    for (cols,rows,w,h) in [(237,61,2560,1600),(237,61,509,337),(80,24,17,13),(1,1,97,59),(80,24,511,383)] {
        for opaque in [false,true] {
            let mut pipeline=GpuPipeline::with_profile(true,profile).unwrap();
            let mut grid=GpuGrid::with_profile(cols,rows,8.,profile);grid.set_size(w,h,1.);
            let mut cells:Vec<DirectCell>=(0..cols*rows).map(|i|DirectCell::new(
                i%cols,i/cols,char::from_u32(0x100+(i%400)as u32).unwrap(),
                ((i%255)as u8,120,220),if i%3==0{Some((30,60,90))}else{None},if i%5==0{4}else{0},
            )).collect();
            gl::Viewport(0,0,w,h);gl::ClearColor(0.13,0.21,0.34,0.55);gl::Clear(gl::COLOR_BUFFER_BIT);
            for step in 0..5 {
                let cell=match step {1=>0,2=>cells.len()/2,_=>cells.len()-1};
                if step>0 {cells[cell].color=(step*43,2,255-step*17);cells[cell].set_background(Some((step,55,100)));}
                let x=cells[cell].x as i32;let y=cells[cell].y as i32;
                let x0=x*w/cols as i32;let x1=(x+1)*w/cols as i32;
                let y0=y*h/rows as i32;let y1=(y+1)*h/rows as i32;
                let clips=[[x0,y0,x1-x0,y1-y0],[w/3,0,1,h],[0,h/3,w,1],[0,0,1,1],[w-1,h-1,1,1],[w,0,0,h]];
                grid.fill(&cells).unwrap();let _=grid.damage_tiles();
                pipeline.draw(&mut grid,true,opaque,if step==0||full_redraw{None}else{Some(&clips)});
                vertices+=pipeline.last_draw_totals()[1];
                assert_eq!(gl::GetError(),gl::NO_ERROR,"clip profile{profile:?} step{step}");
                let mut pixels=vec![0;w as usize*h as usize*4];
                gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());
                assert_eq!(gl::GetError(),gl::NO_ERROR);snapshots.push(pixels);
            }
        }
    }
    (snapshots,vertices)
}
#[test]
#[ignore="combined R26+backend exact full redraw oracle, overlaps and pixels outside damage"]
fn optimized_profiles_preserve_coherent_clips() {unsafe {
    let _context=Sandbox::new();
    let(full,_)=coherent_clips(RenderProfile::Reference,true);
    let(reference,_)=coherent_clips(RenderProfile::Reference,false);
    assert_pixels_equal(&full,&reference,"coherent original oracle");
    for profile in [RenderProfile::Clipped,RenderProfile::Axis] {
        let(candidate,_)=coherent_clips(profile,false);
        assert_pixels_equal(&reference,&candidate,profile.name());
    }
}}

#[test]
#[ignore="explicit GPU timer capability/equivalence; not a resource benchmark"]
fn gpu_timer_is_async_and_preserves_reference_pixels(){unsafe{
    let _context=Sandbox::new();
    let(a,_,off)=frames_timing(RenderProfile::Reference,false);assert!(off.is_empty(),"OFF must not initialize/query timer");
    let(b,_,events)=frames_timing(RenderProfile::Reference,true);
    assert_pixels_equal(&a,&b,"GPU timestamp instrumentation must preserve exact images");
    for e in &events{eprintln!("GPU_TIMER_GATE {e}");}
    assert!(events.iter().any(|e|e["event"]=="gpu_timer_capability"&&e["available"]==true),"timer unavailable in this context; do not claim timing");
    assert!(events.iter().any(|e|e["event"]=="gpu_elapsed"),"no asynchronously completed valid samples");
    assert!(!events.iter().any(|e|e["event"]=="gpu_timer_unavailable"||e["event"]=="gpu_timer_invalid"));
}}

#[test]
#[ignore="exact axis lookup on three coherent previous buffers, age2/3, erase and max-texture fallback"]
fn optimized_profiles_preserve_buffer_age_and_fallback(){unsafe{
    let _context=Sandbox::new();
    for profile in [RenderProfile::Clipped,RenderProfile::Axis] {
    let mut reference=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();
    let mut candidate=GpuPipeline::with_profile(true,profile).unwrap();
    let(mut a,mut b)=(GpuGrid::with_profile(80,24,8.,RenderProfile::Reference),GpuGrid::with_profile(80,24,8.,profile));
    let mut cells:Vec<DirectCell>=(0..80*24).map(|i|DirectCell::new(i%80,i/80,char::from_u32(0x100+(i%400)as u32).unwrap(),((i%251)as u8,77,180),if i%3==0{Some((19,38,57))}else{None},if i%7==0{4}else{0})).collect();
    let(mut textures,mut fbos)=([0;4],[0;4]);gl::GenTextures(4,textures.as_mut_ptr());gl::GenFramebuffers(4,fbos.as_mut_ptr());
    let mut ages=vec![];
    let max=candidate.axis.as_ref().map(|axis|axis.max_for_test());
    for opaque in [true,false]{
    let mut previous=[None;3];let mut history:Vec<[i32;4]>=vec![];
    for step in 0..12usize{
        let(w,h)=if step<6{(511,383)}else if step<9{(509,337)}else{(509,339)};
        if [0,6,9].contains(&step){
            previous=[None;3];
            for i in 0..4{gl::ActiveTexture(gl::TEXTURE0);gl::BindTexture(gl::TEXTURE_2D,textures[i]);gl::TexParameteri(gl::TEXTURE_2D,gl::TEXTURE_MIN_FILTER,gl::NEAREST as i32);gl::TexParameteri(gl::TEXTURE_2D,gl::TEXTURE_MAG_FILTER,gl::NEAREST as i32);gl::TexImage2D(gl::TEXTURE_2D,0,gl::RGBA8 as i32,w,h,0,gl::RGBA,gl::UNSIGNED_BYTE,std::ptr::null());gl::BindFramebuffer(gl::FRAMEBUFFER,fbos[i]);gl::FramebufferTexture2D(gl::FRAMEBUFFER,gl::COLOR_ATTACHMENT0,gl::TEXTURE_2D,textures[i],0);assert_eq!(gl::CheckFramebufferStatus(gl::FRAMEBUFFER),gl::FRAMEBUFFER_COMPLETE);}
        }
        let index=if step%2==0{0}else{cells.len()-1};
        cells[index].ch=if step%3==0{' '}else{'界'};cells[index].color=(step as u8*19,120,88);cells[index].set_background(if step%2==0{None}else{Some((2,3,4))});
        let(x,y)=(cells[index].x as i32,cells[index].y as i32);let(x0,x1,y0,y1)=(x*w/80,(x+1)*w/80,y*h/24,(y+1)*h/24);
        history.push([x0,y0,x1-x0,y1-y0]);
        a.set_size(w,h,1.);b.set_size(w,h,1.);a.fill(&cells).unwrap();b.fill(&cells).unwrap();gl::Viewport(0,0,w,h);
        gl::BindFramebuffer(gl::FRAMEBUFFER,fbos[0]);reference.draw(&mut a,true,opaque,None);
        let mut expected=vec![0;w as usize*h as usize*4];gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,expected.as_mut_ptr().cast());
        let slot=[0,1,2,0,2,1,0,1,2,0,2,1][step];let clips=previous[slot].map(|last:usize|{ages.push(step-last);history[last+1..=step].to_vec()});
        // Force reference fallback without exceeding a real context allocation.
        if let Some(axis)=candidate.axis.as_mut(){axis.set_max_for_test(if step==4{0}else{max.unwrap()});}
        gl::BindFramebuffer(gl::FRAMEBUFFER,fbos[slot+1]);candidate.draw(&mut b,true,opaque,clips.as_deref());previous[slot]=Some(step);
        if let Some(axis)=candidate.axis.as_ref(){
            assert_eq!(axis.active,step!=4);
            if ![0,6,9].contains(&step){assert_eq!(axis.upload_bytes,0,"stable or fallback must not rebuild");}
            else{assert_eq!(axis.rebuilds,if step==9{1}else{2});}
            assert_eq!(candidate.profile_status(&b)["fallback"].is_null(),step!=4);
        }
        assert_eq!(a.fg,b.fg);assert_eq!(a.bg,b.bg);assert_eq!(a.slots,b.slots);
        let mut got=vec![0;expected.len()];gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,got.as_mut_ptr().cast());assert_eq!(gl::GetError(),gl::NO_ERROR);
        assert_pixels_equal(&[expected],&[got],"axis age3/coherent outside union/erase/resize/fallback");
    }
    }
    assert!(ages.contains(&2)&&ages.contains(&3));
    gl::BindFramebuffer(gl::FRAMEBUFFER,0);gl::DeleteFramebuffers(4,fbos.as_ptr());gl::DeleteTextures(4,textures.as_ptr());
    }
}}

#[test]
#[ignore="product profiles ignore inherited trial switches; constructor route and effective metadata"]
fn optimized_profiles_ignore_trials_and_report_effective_route(){unsafe{
    let _context=Sandbox::new();
    let old=crate::render_profile::LEGACY_TRIALS.iter().map(|key|(*key,std::env::var_os(key))).collect::<Vec<_>>();
    let previous=std::env::var_os("TTFX_BG_RENDER_PROFILE");
    for key in crate::render_profile::LEGACY_TRIALS {std::env::set_var(key,"1");}
    for value in [None,Some("reference"),Some(""),Some("invalid"),Some("nonunicode"),Some("clipped"),Some("axis")] {
        if value==Some("nonunicode") {
            use std::os::unix::ffi::OsStringExt;
            std::env::set_var("TTFX_BG_RENDER_PROFILE",std::ffi::OsString::from_vec(vec![0xff]));
        } else if let Some(value)=value {std::env::set_var("TTFX_BG_RENDER_PROFILE",value);}else{std::env::remove_var("TTFX_BG_RENDER_PROFILE");}
        let profile=RenderProfile::parse(value);
        let mut grid=GpuGrid::new(20,20,8.);grid.set_size(320,240,1.);grid.fill(&[]).unwrap();
        let mut pipeline=GpuPipeline::new(true).unwrap();
        gl::Viewport(0,0,320,240);pipeline.draw(&mut grid,true,true,None);
        let status=pipeline.profile_status(&grid);eprintln!("RENDER_PROFILE_GATE {status}");
        assert_eq!(status["profile"],profile.name());assert_eq!(status["backend"],profile.name());assert!(status["fallback"].is_null());
        assert_eq!(pipeline.instanced_cells,profile==RenderProfile::Clipped);
        assert_eq!(pipeline.axis.is_some(),profile==RenderProfile::Axis);
        assert_eq!(status["cache_payload_bytes"],if profile.cached(){crate::glyph_slot_cache::SlotCache::payload_bytes()}else{0});
        assert!(pipeline.cell_upload_cache.is_none());assert!(pipeline.timer.is_none());
        assert_eq!(gl::GetError(),gl::NO_ERROR);
    }
    for(key,value)in old{if let Some(value)=value{std::env::set_var(key,value);}else{std::env::remove_var(key);}}
    if let Some(value)=previous{std::env::set_var("TTFX_BG_RENDER_PROFILE",value);}else{std::env::remove_var("TTFX_BG_RENDER_PROFILE");}
}}

#[test]
#[ignore="axis allocation error response preserves exact reference output and recovers, no per-frame query"]
fn optimized_axis_upload_error_falls_back_and_recovers(){unsafe{
    let _context=Sandbox::new();
    let mut pipeline=GpuPipeline::with_profile(true,RenderProfile::Axis).unwrap();
    let mut reference=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();
    let(mut a,mut b)=(GpuGrid::with_profile(20,20,8.,RenderProfile::Reference),GpuGrid::with_profile(20,20,8.,RenderProfile::Axis));
    for(step,(w,fail))in[(320,true),(320,false),(321,false),(321,false)].into_iter().enumerate(){
        let fallback=step<2;let h=240;gl::Viewport(0,0,w,h);
        a.set_size(w,h,1.);b.set_size(w,h,1.);
        let cells=[DirectCell::new(0,0,'界',(92,64,138),Some((255,0,255)),4)];a.fill(&cells).unwrap();b.fill(&cells).unwrap();
        pipeline.axis.as_mut().unwrap().fail_upload_for_test(fail);
        reference.draw(&mut a,true,false,None);let mut expected=vec![0;w as usize*h as usize*4];gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,expected.as_mut_ptr().cast());
        pipeline.draw(&mut b,true,false,None);let mut got=vec![0;expected.len()];gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,got.as_mut_ptr().cast());
        assert_pixels_equal(&[expected],&[got],"axis upload error/fallback/recovery");
        let status=pipeline.profile_status(&b);assert_eq!(status["backend"],if fallback{"reference"}else{"axis"});assert_eq!(status["fallback"].as_str(),fallback.then_some("axis_upload_gl_error"));
        if step==1 || step==3 {assert_eq!(pipeline.axis.as_ref().unwrap().rebuilds,0);assert_eq!(pipeline.axis.as_ref().unwrap().upload_bytes,0);}
        assert_eq!(gl::GetError(),gl::NO_ERROR);
    }
}}

#[test]
#[ignore="same-context reclamation and foreign-context safety for program, VAO and all textures"]
fn optimized_profile_gl_resources_follow_owner_context(){unsafe{
    let owner=Sandbox::new();
    for profile in [RenderProfile::Reference,RenderProfile::Clipped,RenderProfile::Axis] {
        for _ in 0..3 {
            let mut grid=GpuGrid::with_profile(20,20,8.,profile);grid.set_size(320,240,1.);grid.fill(&[]).unwrap();
            let mut pipeline=GpuPipeline::with_profile(true,profile).unwrap();gl::Viewport(0,0,320,240);pipeline.draw(&mut grid,true,true,None);
            let(program,vao)=(pipeline.program,pipeline.vao);let mut textures=vec![pipeline.fg_tex,pipeline.bg_tex,pipeline.atlas_tex];
            if let Some(axis)=pipeline.axis.as_ref(){textures.extend(axis.textures_for_test());}
            assert_ne!(gl::IsProgram(program),0);assert!(textures.iter().all(|&t|gl::IsTexture(t)!=0));
            let stranger=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();let stranger_program=stranger.program;
            drop(pipeline);
            assert_eq!(gl::IsProgram(program),0);assert_eq!(gl::IsVertexArray(vao),0);assert!(textures.iter().all(|&t|gl::IsTexture(t)==0));
            let mut current=0;gl::GetIntegerv(gl::CURRENT_PROGRAM,&mut current);assert_eq!(current as u32,stranger_program);drop(stranger);
        }
    }
    // A context switch must never use object IDs captured from the old context.
    let orphan=GpuPipeline::with_profile(true,RenderProfile::Axis).unwrap();
    let other=eglCreateContext(owner.display,owner.config,std::ptr::null_mut(),[0x3098,3,0x3038].as_ptr());assert!(!other.is_null());
    assert_ne!(eglMakeCurrent(owner.display,owner.surface,owner.surface,other),0);
    let survivor=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();let id=survivor.program;
    drop(orphan);assert_ne!(gl::IsProgram(id),0);drop(survivor);
    assert_ne!(eglMakeCurrent(owner.display,owner.surface,owner.surface,owner.context),0);eglDestroyContext(owner.display,other);
    assert_eq!(gl::GetError(),gl::NO_ERROR);
}}

#[test]
#[ignore="optional backend shader failure compiles reference, retains cache, exact output"]
fn optimized_profiles_backend_compile_failure_uses_reference(){unsafe{
    let _context=Sandbox::new();
    let (expected,_)=frames(RenderProfile::Reference);
    FORCE_BACKEND_SHADER_FAILURE.with(|fail|fail.set(true));
    for profile in [RenderProfile::Clipped,RenderProfile::Axis] {
        let(mut grid,mut pipeline)=(GpuGrid::with_profile(20,20,8.,profile),GpuPipeline::with_profile(true,profile).unwrap());
        grid.set_size(320,240,1.);grid.fill(&[]).unwrap();pipeline.draw(&mut grid,true,true,None);
        let status=pipeline.profile_status(&grid);assert_eq!(status["backend"],"reference");assert_eq!(status["fallback"],"backend_initialization_failed");assert_eq!(status["cache_payload_bytes"],crate::glyph_slot_cache::SlotCache::payload_bytes());
        let (got,_)=frames(profile);assert_pixels_equal(&expected,&got,"shader compilation fallback");
    }
    FORCE_BACKEND_SHADER_FAILURE.with(|fail|fail.set(false));assert_eq!(gl::GetError(),gl::NO_ERROR);
}}

/// Damage-driven partial redraws and row-span uploads (the product loop: fill,
/// damage tiles, clip) on a coherent previous image must equal the same loop
/// on a second pipeline and a full redraw from whole-plane uploads.
unsafe fn damage_redraw_pair(cols:usize,rows:usize,w:i32,h:i32,opaque:bool,steps:usize,oracle_full:bool)->(Vec<Vec<u8>>,Vec<Vec<u8>>,Vec<u64>) {
    let mut candidate=GpuPipeline::with_profile(true,RenderProfile::Clipped).unwrap();
    // Oracle: the same exact cell mapping, with the same clips or a full redraw.
    let mut reference=GpuPipeline::with_profile(true,RenderProfile::Clipped).unwrap();
    let(mut a,mut b)=(GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped),GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped));
    a.set_size(w,h,1.);b.set_size(w,h,1.);
    let(mut textures,mut fbos)=([0;2],[0;2]);gl::GenTextures(2,textures.as_mut_ptr());gl::GenFramebuffers(2,fbos.as_mut_ptr());
    for i in 0..2 {
        gl::ActiveTexture(gl::TEXTURE0);gl::BindTexture(gl::TEXTURE_2D,textures[i]);
        gl::TexImage2D(gl::TEXTURE_2D,0,gl::RGBA8 as i32,w,h,0,gl::RGBA,gl::UNSIGNED_BYTE,std::ptr::null());
        gl::BindFramebuffer(gl::FRAMEBUFFER,fbos[i]);gl::FramebufferTexture2D(gl::FRAMEBUFFER,gl::COLOR_ATTACHMENT0,gl::TEXTURE_2D,textures[i],0);
        assert_eq!(gl::CheckFramebufferStatus(gl::FRAMEBUFFER),gl::FRAMEBUFFER_COMPLETE);
        gl::ClearColor(0.13,0.21,0.34,0.55);gl::Clear(gl::COLOR_BUFFER_BIT);
    }
    gl::Viewport(0,0,w,h);
    let glyphs=['A','█','あ',' ','_','界','M','|','.'];
    let mut cells:Vec<DirectCell>=(0..cols*rows).filter(|i|i%4!=1).map(|i|DirectCell::new(
        i%cols,i/cols,glyphs[i%glyphs.len()],((i%251)as u8,120,220),
        if i%3==0{Some((30,60,90))}else{None},[0,1,4,64,32][i%5],
    )).collect();
    let mut seed=0x9e3779b9u64;let mut next=||{seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;seed};
    let(mut got,mut want,mut calls)=(vec![],vec![],vec![]);
    for step in 0..steps {
        if step>0 && !cells.is_empty() {
            // Scattered changes: a few hundred cells, erasures and moves.
            for _ in 0..[3,40,400,1500][step%4] {
                let i=(next() as usize)%cells.len();
                match next()%4 {
                    0=>cells[i].ch=glyphs[(next() as usize)%glyphs.len()],
                    1=>cells[i].color=((next()%256)as u8,(next()%256)as u8,7),
                    2=>cells[i].set_background(if next()%2==0{None}else{Some((9,(next()%256)as u8,40))}),
                    _=>{cells[i].x=((next() as usize)%cols) as u16;cells[i].y=((next() as usize)%rows) as u16;}
                }
            }
            if step%5==0 {cells.truncate(cells.len()*9/10);}
        }
        a.fill(&cells).unwrap();b.fill(&cells).unwrap();
        let clip=a.damage_tiles().map(|tiles|a.tiles_to_rects(&tiles));
        // The full-redraw oracle never runs damage_tiles: it uploads whole planes.
        let oracle_clip=if oracle_full{None}else{b.damage_tiles().map(|tiles|b.tiles_to_rects(&tiles))};
        if !oracle_full {assert_eq!(clip,oracle_clip);}
        gl::BindFramebuffer(gl::FRAMEBUFFER,fbos[0]);candidate.draw(&mut a,true,opaque,clip.as_deref());
        calls.push(candidate.last_draw_work()[2]);
        let mut pixels=vec![0;w as usize*h as usize*4];gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());got.push(pixels);
        gl::BindFramebuffer(gl::FRAMEBUFFER,fbos[1]);reference.draw(&mut b,true,opaque,if oracle_full{None}else{oracle_clip.as_deref()});
        let mut pixels=vec![0;w as usize*h as usize*4];gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());want.push(pixels);
        assert_eq!(gl::GetError(),gl::NO_ERROR);
    }
    gl::BindFramebuffer(gl::FRAMEBUFFER,0);gl::DeleteFramebuffers(2,fbos.as_ptr());gl::DeleteTextures(2,textures.as_ptr());
    (got,want,calls)
}
#[test]
#[ignore="damage redraws and row-span uploads on coherent buffers equal full redraws"]
fn damage_redraws_match_full_redraw(){unsafe{
    let _context=Sandbox::new();
    for (cols,rows,w,h) in [(237,61,2560,1600),(284,88,2560,1600),(80,24,511,383),(80,24,17,13),(1,1,97,59)] {
        for opaque in [true,false] {
            let(got,want,calls)=damage_redraw_pair(cols,rows,w,h,opaque,11,false);
            assert_pixels_equal(&want,&got,&format!("damage loop twice {cols}x{rows} {w}x{h} opaque{opaque}"));
            let(got,want,_)=damage_redraw_pair(cols,rows,w,h,opaque,11,true);
            assert_pixels_equal(&want,&got,&format!("damage loop vs full redraw {cols}x{rows} {w}x{h} opaque{opaque}"));
            eprintln!("DAMAGE_GATE {cols}x{rows} {w}x{h} opaque{opaque} draw_calls={calls:?}");
        }
    }
}}

unsafe fn texture_bytes(tex:u32,cols:i32,rows:i32)->Vec<u8> {
    let mut fbo=0;gl::GenFramebuffers(1,&mut fbo);gl::BindFramebuffer(gl::FRAMEBUFFER,fbo);
    gl::FramebufferTexture2D(gl::FRAMEBUFFER,gl::COLOR_ATTACHMENT0,gl::TEXTURE_2D,tex,0);
    assert_eq!(gl::CheckFramebufferStatus(gl::FRAMEBUFFER),gl::FRAMEBUFFER_COMPLETE);
    let mut bytes=vec![0;cols as usize*rows as usize*4];
    gl::ReadPixels(0,0,cols,rows,gl::RGBA,gl::UNSIGNED_BYTE,bytes.as_mut_ptr().cast());
    gl::BindFramebuffer(gl::FRAMEBUFFER,0);gl::DeleteFramebuffers(1,&fbo);
    bytes
}
#[test]
#[ignore="row-span uploads: cell textures equal the CPU planes after any fill/damage/draw/resize order"]
fn partial_uploads_keep_cell_textures_exact(){unsafe{
    let _context=Sandbox::new();
    for profile in [RenderProfile::Reference,RenderProfile::Clipped,RenderProfile::Axis] {
        let mut pipeline=GpuPipeline::with_profile(true,profile).unwrap();
        let mut grid=GpuGrid::with_profile(40,20,8.,profile);
        let(mut cols,mut w)=(40usize,400);grid.set_size(w,200,1.);gl::Viewport(0,0,w,200);
        let mut seed=0x2545f4914f6cdd1du64;let mut next=||{seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;seed};
        // A few recurring frames make "changed, then changed back" common.
        let frames:Vec<Vec<DirectCell>>=(0..4).map(|f|(0..60).map(|i|DirectCell::new((i*7+f*3)%40,(i*3+f*f)%20,
            ['a','b','█','界'][(i+f)%4],(f as u8*60,i as u8,9),if (i+f)%3==0{Some((1,f as u8,3))}else{None},0)).collect()).collect();
        let(mut sent,mut partial)=(0,0);
        for step in 0..2000 {
            match next()%7 {
                0|1|2=>{grid.fill(&frames[(next()%4) as usize]).unwrap();}
                3|4=>{let _=grid.damage_tiles();}
                5=>{
                    pipeline.draw(&mut grid,true,true,None);sent+=1;
                    let bytes=pipeline.last_cell_upload_bytes();
                    if bytes[0]+bytes[1]<grid.fg.len()*2 {partial+=1;}
                    let(c,r)=(pipeline.grid.0,pipeline.grid.1);
                    assert_eq!(texture_bytes(pipeline.fg_tex,c,r),grid.fg,"fg texture {profile:?} step{step}");
                    if pipeline.bg_tex_size == (c, r) {
                        let expected_bg = if grid.bg.is_empty() { vec![0u8; c as usize * r as usize * 4] } else { grid.bg.clone() };
                        assert_eq!(texture_bytes(pipeline.bg_tex,c,r),expected_bg,"bg texture {profile:?} step{step}");
                    } else {
                        assert!(!grid.bg_used, "unallocated bg_tex while bg_used=true {profile:?} step{step}");
                    }
                }
                _=>if next()%8==0 {
                    // Resize: new grid geometry and atlas.
                    cols=if cols==40{39}else{40};w=cols as i32*10;
                    grid=if next()%2==0{GpuGrid::with_profile(cols,20,8.,profile)}else{grid};
                    grid.set_size(w,200,1.);gl::Viewport(0,0,w,200);
                },
            }
            assert_eq!(gl::GetError(),gl::NO_ERROR);
        }
        eprintln!("PARTIAL_UPLOAD_GATE {profile:?} draws={sent} partial={partial}");
        assert!(partial>20&&partial<sent);
    }
}}

/// A dense grid (the M2's auto+4 density on a 2560x1600 surface) redrawn
/// whole or through a large clip takes the 3-vertex fullscreen triangle, a
/// small clip keeps per-cell quads, and every pixel equals the reference.
#[test]
#[ignore="dense-grid TBDR route: fullscreen triangle above the instance limit, exact pixels"]
fn dense_grids_draw_from_the_fullscreen_triangle_with_identical_pixels(){unsafe{
    let _context=Sandbox::new();
    let(cols,rows,w,h)=(936usize,279usize,2560,1600);
    let cells:Vec<DirectCell>=(0..cols*rows).filter(|i|i%3!=1).map(|i|DirectCell::new(
        i%cols,i/cols,['A','█','あ','.','M'][i%5],((i%251)as u8,(i%97)as u8,200),
        if i%4==0{Some((20,40,(i%200)as u8))}else{None},[0,1,4][i%3],
    )).collect();
    let small=[[w/2,h/2,9,9]];
    let large=[[0,0,w*3/4,h*3/4]];
    let mut images=vec![];
    for profile in [RenderProfile::Reference,RenderProfile::Clipped] {
        let mut pipeline=GpuPipeline::with_profile(true,profile).unwrap();
        let mut grid=GpuGrid::with_profile(cols,rows,8.,profile);grid.set_size(w,h,1.);
        gl::Viewport(0,0,w,h);gl::ClearColor(0.13,0.21,0.34,0.55);gl::Clear(gl::COLOR_BUFFER_BIT);
        let mut shots=vec![];
        for (step,clip) in [None,Some(&large[..]),Some(&small[..])].into_iter().enumerate() {
            let mut frame=cells.clone();
            for c in frame.iter_mut().skip(step).step_by(7) {c.color=(255,step as u8*80,9);}
            grid.fill(&frame).unwrap();let _=grid.damage_tiles();
            pipeline.draw(&mut grid,true,step!=1,clip);
            assert_eq!(gl::GetError(),gl::NO_ERROR);
            if profile==RenderProfile::Clipped {
                let [verts,instances,calls]=pipeline.last_draw_work();
                match step {
                    // 261k cells whole, ~147k under the large clip: 3 vertices each.
                    0|1=>{assert_eq!((verts,instances,calls),(3,1,1),"step {step}");assert_eq!(pipeline.last_draw_totals(),[1,3]);}
                    _=>{assert_eq!(verts,6);assert!(instances>0&&instances<=crate::gpu_cell_quads::MAX_INSTANCES_PER_DRAW as u64);}
                }
            }
            let mut pixels=vec![0;w as usize*h as usize*4];
            gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());
            shots.push(pixels);
        }
        images.push(shots);
    }
    assert_pixels_equal(&images[0],&images[1],"dense grid triangle vs reference");
}}

/// Render `cells` (with the disk `frame`, if any) whole into a fresh RGBA8
/// target and read it back; also the GPU time of `repeat` more redraws.
unsafe fn horizon_image(pipeline:&mut GpuPipeline,grid:&mut GpuGrid,cells:&[DirectCell],frame:Option<crate::horizon_gpu::HorizonGpuFrame>,w:i32,h:i32,clip:Option<&[[i32;4]]>,repeat:usize)->(Vec<u8>,f64) {
    let(mut tex,mut fbo)=(0,0);gl::GenTextures(1,&mut tex);gl::GenFramebuffers(1,&mut fbo);
    gl::ActiveTexture(gl::TEXTURE0);gl::BindTexture(gl::TEXTURE_2D,tex);
    gl::TexImage2D(gl::TEXTURE_2D,0,gl::RGBA8 as i32,w,h,0,gl::RGBA,gl::UNSIGNED_BYTE,std::ptr::null());
    gl::BindFramebuffer(gl::FRAMEBUFFER,fbo);gl::FramebufferTexture2D(gl::FRAMEBUFFER,gl::COLOR_ATTACHMENT0,gl::TEXTURE_2D,tex,0);
    assert_eq!(gl::CheckFramebufferStatus(gl::FRAMEBUFFER),gl::FRAMEBUFFER_COMPLETE);
    gl::Viewport(0,0,w,h);gl::ClearColor(1.,0.,1.,1.);gl::Clear(gl::COLOR_BUFFER_BIT);
    grid.set_size(w,h,1.);grid.want_ramp(frame.is_some());
    grid.fill(cells).unwrap();let _=grid.damage_tiles();
    pipeline.set_horizon_frame(frame);
    pipeline.draw(grid,true,true,clip);
    assert_eq!(gl::GetError(),gl::NO_ERROR,"GL error drawing the horizon");
    let mut pixels=vec![0;w as usize*h as usize*4];
    gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());
    let mut ms=0.;
    if repeat>0 {
        gl::Finish();let start=std::time::Instant::now();
        for _ in 0..repeat {pipeline.draw(grid,false,true,clip);}
        gl::Finish();ms=start.elapsed().as_secs_f64()*1e3/repeat as f64;
    }
    gl::BindFramebuffer(gl::FRAMEBUFFER,0);gl::DeleteFramebuffers(1,&fbo);gl::DeleteTextures(1,&tex);
    (pixels,ms)
}

/// The Event Horizon disk, shadow, photon ring, hot spots and every particle
/// as the GLES 3.0 shader traces them on a real GPU, against the CPU trace
/// through the ordinary cell pipeline.
#[test]
#[ignore="Event Horizon GLES3 shader on a real GPU versus the CPU ray trace: fidelity and timings"]
fn event_horizon_shader_matches_the_cpu_trace(){unsafe{
    use crate::scenes3d::tests::{busy_horizon,horizon_both_ways,horizon_draw_ms};
    use crate::interactive_matrix::Sound;
    let _context=Sandbox::new();
    for (cols,rows,w,h) in [(240usize,68usize,1920,1088),(936,279,2560,1600)] {
        let hz=busy_horizon(cols,rows);
        let sound=Sound{bass:0.4,treble:0.5};
        let(cpu,gpu,frame)=horizon_both_ways(&hz,cols,rows,&sound,(0.35,-0.2));
        let mut reference=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();
        let mut a=GpuGrid::with_profile(cols,rows,8.,RenderProfile::Reference);
        let(want,cpu_gpu_ms)=horizon_image(&mut reference,&mut a,&cpu,None,w,h,None,20);
        let mut pipeline=GpuPipeline::with_profile(true,RenderProfile::Clipped).unwrap();
        assert!(pipeline.ensure_horizon(),"the Event Horizon shader compiles and links");
        let mut b=GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped);
        let(got,gpu_ms)=horizon_image(&mut pipeline,&mut b,&gpu,Some(frame),w,h,None,20);
        let traced=pipeline.last_horizon_cells();
        assert!(b.ramp_slots().is_some_and(|s|s.iter().all(|s|*s>0)),"ramp glyphs seeded");
        // Cell k spans pixels [floor(k*w/cols), floor((k+1)*w/cols)); GL rows are bottom-up.
        let cell_of=|px:usize,py:usize|((px*cols)/w as usize,(((h as usize-1-py))*rows)/h as usize);
        let [x0,y0,x1,y1]=frame.disk_bounds;
        let inside=|c:(usize,usize)|c.0 as i32>=x0&&c.0 as i32<=x1&&c.1 as i32>=y0&&c.1 as i32<=y1;
        let(mut same,mut total,mut sq,mut outside_diff,mut bright,mut cells_diff)=(0usize,0usize,0f64,0usize,0usize,std::collections::HashSet::new());
        for py in 0..h as usize { for px in 0..w as usize {
            let i=(py*w as usize+px)*4;let c=cell_of(px,py);
            let(p,q)=(&want[i..i+3],&got[i..i+3]);
            if !inside(c) {if p!=q {outside_diff+=1;} continue;}
            total+=1;if p==q {same+=1;} else {cells_diff.insert(c);}
            for k in 0..3 {let d=p[k] as f64-q[k] as f64;sq+=d*d;}
            if q[0] as u32+q[1] as u32>300 {bright+=1;}
        }}
        let mse=sq/(total*3).max(1) as f64;let psnr=if mse==0.{f64::INFINITY}else{10.*(255f64*255./mse).log10()};
        let traced_cells=((x1-x0+1)*(y1-y0+1)) as usize;
        // The hole: the centre cells are the shadow on both routes.
        let v=[0usize,1,2].map(|k|-frame.cam_pos[0]*[frame.cam_right,frame.cam_up,frame.cam_fwd][k][0]-frame.cam_pos[1]*[frame.cam_right,frame.cam_up,frame.cam_fwd][k][1]-frame.cam_pos[2]*[frame.cam_right,frame.cam_up,frame.cam_fwd][k][2]);
        let(hx,hy)=(frame.cam_cx+v[0]/v[2]*frame.cam_f*frame.aspect,frame.cam_cy-v[1]/v[2]*frame.cam_f);
        let mut dark=0;
        for (dx,dy) in [(0i32,0i32),(-1,0),(1,0),(0,-1),(0,1)] {
            let(cx,cy)=((hx as i32+dx) as usize,(hy as i32+dy) as usize);
            let px=((cx as f64+0.5)*w as f64/cols as f64) as usize;let py=h as usize-1-((cy as f64+0.5)*h as f64/rows as f64) as usize;
            let i=(py*w as usize+px)*4;
            if got[i..i+3]==[0,0,0] && want[i..i+3]==[0,0,0] {dark+=1;}
        }
        let(cpu_ms,route_ms)=horizon_draw_ms(&hz,cols,rows,&sound,30);
        eprintln!("HORIZON_GPU {cols}x{rows} {w}x{h}: traced={traced} cells (rect {traced_cells}), identical pixels in disk rect {:.3}%, PSNR {psnr:.1} dB, cells differing {} of {traced_cells} ({:.2}%), bright px {bright}, outside-rect diffs {outside_diff}, shadow centre {dark}/5",
            100.*same as f64/total as f64,cells_diff.len(),100.*cells_diff.len() as f64/traced_cells as f64);
        eprintln!("HORIZON_TIMING {cols}x{rows}: CPU Horizon::draw {cpu_ms:.3} ms, GPU-route CPU draw {route_ms:.3} ms ({:.1}x less); GPU frame: cells-only {cpu_gpu_ms:.3} ms, horizon two-pass {gpu_ms:.3} ms",cpu_ms/route_ms.max(1e-6));
        assert_eq!(outside_diff,0,"outside the disk rectangle both routes draw the same sparse cells");
        assert_eq!(dark,5,"a dark shadow at the centre");
        assert!(bright>1000,"a bright disk");
        assert!(traced>0 && traced as usize<=traced_cells);
        assert!(psnr>30.,"visually close: PSNR {psnr:.1} dB");
        assert!(cells_diff.len()*100<traced_cells*2,"under 2% of disk cells differ: {}",cells_diff.len());
        // A clipped redraw traces only what it shows and leaves the rest alone.
        let mut c=GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped);
        let clip=[[0,0,w/3,h]];
        let(part,_)=horizon_image(&mut pipeline,&mut c,&gpu,Some(frame),w,h,Some(&clip),0);
        assert!(pipeline.last_horizon_cells()<traced,"the clip limits pass 1");
        for py in 0..h as usize { for px in 0..w as usize {
            let i=(py*w as usize+px)*4;
            if px<(w/3) as usize {assert_eq!(part[i..i+4],got[i..i+4],"clipped pixel {px},{py}");}
            else {assert_eq!(part[i..i+4],[255,0,255,255],"pixel {px},{py} outside the clip untouched");}
        }}
        let clips=multi_clip(w,h);
        let mut m=GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped);
        let(multi,_)=horizon_image(&mut pipeline,&mut m,&gpu,Some(frame),w,h,Some(&clips),0);
        let multi_cells=pipeline.last_horizon_cells();
        assert_multi_clip(&multi,&got,w,h,&clips,"horizon");
        eprintln!("HORIZON_HASH {cols}x{rows}: full={:016x} clipped={:016x} multi={:016x} multi_cells={multi_cells}",fnv64(&got),fnv64(&part),fnv64(&multi));
    }
    // A shader that fails to compile leaves the CPU trace in charge, cleanly.
    FORCE_HORIZON_SHADER_FAILURE.with(|f|f.set(true));
    let mut broken=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();
    assert!(!broken.ensure_horizon()&&!broken.horizon_ready());
    FORCE_HORIZON_SHADER_FAILURE.with(|f|f.set(false));
    let mut g=GpuGrid::with_profile(40,20,8.,RenderProfile::Reference);
    let frame=crate::horizon_gpu::HorizonGpuFrame{cols:40,rows:20,disk_bounds:[2,2,30,15],..Default::default()};
    let _=horizon_image(&mut broken,&mut g,&[],Some(frame),400,200,None,0);
    assert_eq!(broken.last_horizon_cells(),0);
}}

/// FNV-1a 64 of an RGBA readback, printed so runs before and after a change
/// can be compared bit for bit.
fn fnv64(bytes:&[u8])->u64 {bytes.iter().fold(0xcbf2_9ce4_8422_2325u64,|h,&b|(h^b as u64).wrapping_mul(0x0100_0000_01b3))}
/// Several overlapping and disjoint clip rectangles (top-left origin), so the
/// Pass-1 draw sees more than one cell region.
fn multi_clip(w:i32,h:i32)->[[i32;4];5] {
    [[0,0,w/4,h/3],[w/5,h/4,w/3,h/3],[w*2/3,h/2,w/4,h/4],[w/2,0,37,53],[w/2+20,40,w/6,h/5]]
}
/// Pixels inside any clip rectangle equal the unclipped image; the rest keep
/// the magenta clear colour.
fn assert_multi_clip(part:&[u8],full:&[u8],w:i32,h:i32,clip:&[[i32;4]],label:&str) {
    for py in 0..h as usize { for px in 0..w as usize {
        let(x,y)=(px as i32,h-1-py as i32);
        let i=(py*w as usize+px)*4;
        if clip.iter().any(|r|x>=r[0]&&x<r[0]+r[2]&&y>=r[1]&&y<r[1]+r[3]) {
            assert_eq!(part[i..i+4],full[i..i+4],"{label} multi-clip pixel {px},{py}");
        } else {
            assert_eq!(part[i..i+4],[255,0,255,255],"{label} multi-clip pixel {px},{py} outside the clip untouched");
        }
    }}
}
/// Render `cells` with an optional unified Pass-1 `GpuSceneFrame` into a fresh
/// RGBA8 target and read back pixels + optional steady-state GPU ms/frame.
unsafe fn scene_image(
    pipeline: &mut GpuPipeline,
    grid: &mut GpuGrid,
    cells: &[DirectCell],
    frame: Option<std::sync::Arc<crate::gpu_scene::GpuSceneFrame>>,
    w: i32,
    h: i32,
    clip: Option<&[[i32; 4]]>,
    repeat: usize,
) -> (Vec<u8>, f64) {
    let (mut tex, mut fbo) = (0, 0);
    gl::GenTextures(1, &mut tex);
    gl::GenFramebuffers(1, &mut fbo);
    gl::ActiveTexture(gl::TEXTURE0);
    gl::BindTexture(gl::TEXTURE_2D, tex);
    gl::TexImage2D(gl::TEXTURE_2D, 0, gl::RGBA8 as i32, w, h, 0, gl::RGBA, gl::UNSIGNED_BYTE, std::ptr::null());
    gl::BindFramebuffer(gl::FRAMEBUFFER, fbo);
    gl::FramebufferTexture2D(gl::FRAMEBUFFER, gl::COLOR_ATTACHMENT0, gl::TEXTURE_2D, tex, 0);
    assert_eq!(gl::CheckFramebufferStatus(gl::FRAMEBUFFER), gl::FRAMEBUFFER_COMPLETE);
    gl::Viewport(0, 0, w, h);
    gl::ClearColor(1., 0., 1., 1.);
    gl::Clear(gl::COLOR_BUFFER_BIT);
    grid.set_size(w, h, 1.);
    grid.want_glyphs(frame.as_ref().map_or(&[], |f| f.glyphs()));
    grid.fill(cells).unwrap();
    let _ = grid.damage_tiles();
    pipeline.set_scene_frame(frame);
    pipeline.draw(grid, true, true, clip);
    assert_eq!(gl::GetError(), gl::NO_ERROR, "GL error drawing GPU scene");
    let mut pixels = vec![0; w as usize * h as usize * 4];
    gl::ReadPixels(0, 0, w, h, gl::RGBA, gl::UNSIGNED_BYTE, pixels.as_mut_ptr().cast());
    let mut ms = 0.;
    if repeat > 0 {
        gl::Finish();
        let start = std::time::Instant::now();
        for _ in 0..repeat {
            pipeline.draw(grid, false, true, clip);
        }
        gl::Finish();
        ms = start.elapsed().as_secs_f64() * 1e3 / repeat as f64;
    }
    gl::BindFramebuffer(gl::FRAMEBUFFER, 0);
    gl::DeleteFramebuffers(1, &fbo);
    gl::DeleteTextures(1, &tex);
    (pixels, ms)
}

/// Compare two rendered RGBA8 images per-pixel (PSNR, exact pixel match) and
/// per-cell (exact cell match and +/-2 LSB color-tolerant cell match).
fn compare_scene_images(
    want: &[u8],
    got: &[u8],
    cols: usize,
    rows: usize,
    w: usize,
    h: usize,
) -> (f64, f64, f64, f64) {
    let total_px = w * h;
    let total_cells = cols * rows;
    let mut exact_px = 0usize;
    let mut sq = 0f64;
    let mut cell_exact = vec![true; total_cells];
    let mut cell_tol2 = vec![true; total_cells];
    for py in 0..h {
        let cy = ((h - 1 - py) * rows) / h;
        let row_off = cy * cols;
        for px in 0..w {
            let i = (py * w + px) * 4;
            let cx = (px * cols) / w;
            let ci = row_off + cx;
            let (p, q) = (&want[i..i + 3], &got[i..i + 3]);
            if p == q {
                exact_px += 1;
            } else {
                cell_exact[ci] = false;
                let max_d = (0..3).map(|k| (p[k] as i32 - q[k] as i32).abs()).max().unwrap_or(0);
                if max_d > 2 {
                    cell_tol2[ci] = false;
                }
                for k in 0..3 {
                    let d = p[k] as f64 - q[k] as f64;
                    sq += d * d;
                }
            }
        }
    }
    let mse = sq / (total_px * 3).max(1) as f64;
    let psnr = if mse == 0. { f64::INFINITY } else { 10. * (255f64 * 255. / mse).log10() };
    let px_pct = 100. * exact_px as f64 / total_px.max(1) as f64;
    let cell_exact_pct = 100. * cell_exact.iter().filter(|&&ok| ok).count() as f64 / total_cells.max(1) as f64;
    let cell_tol2_pct = 100. * cell_tol2.iter().filter(|&&ok| ok).count() as f64 / total_cells.max(1) as f64;
    (psnr, px_pct, cell_exact_pct, cell_tol2_pct)
}

/// Real-GPU EGL equivalence test for `load-canyon` Pass-1 cell-mesh engine vs
/// CPU triangle rasterizer reference.
#[test]
#[ignore = "Load Canyon GLES3 cell-mesh shader on a real GPU versus CPU reference: fidelity and timings"]
fn load_canyon_gpu_matches_cpu_reference() { unsafe {
    use crate::gpu_scene::SceneKind;
    use crate::interactive_matrix::Sound;
    use crate::scenes3d::tests::{busy_canyon, canyon_both_ways, canyon_draw_ms};
    let _context = Sandbox::new();
    let canyon = busy_canyon();
    let sound = Sound { bass: 0.65, treble: 0.45 };
    for (cols, rows, w, h) in [(240usize, 68usize, 1920, 1088), (936, 279, 2560, 1600)] {
        let (cpu, gpu, frame) = canyon_both_ways(&canyon, cols, rows, &sound, (0.25, -0.15));
        let mut reference = GpuPipeline::with_profile(true, RenderProfile::Reference).unwrap();
        let mut a = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
        let (want, cpu_gpu_ms) = scene_image(&mut reference, &mut a, &cpu, None, w, h, None, 20);

        let mut pipeline = GpuPipeline::with_profile(true, RenderProfile::Clipped).unwrap();
        assert!(pipeline.ensure_scene(SceneKind::Canyon), "load-canyon shader compiles and links");
        let mut b = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (got, gpu_ms) = scene_image(&mut pipeline, &mut b, &gpu, Some(frame.clone()), w, h, None, 20);
        let shaded = pipeline.last_horizon_cells();
        assert_eq!(b.glyph_slots().len(), crate::gpu_scene::CANYON_GLYPHS.len());
        assert!(b.glyph_slots().iter().all(|&s| s > 0), "canyon glyphs seeded");

        let (psnr, px_pct, cell_exact_pct, cell_tol2_pct) =
            compare_scene_images(&want, &got, cols, rows, w as usize, h as usize);
        let (cpu_ms, route_ms) = canyon_draw_ms(&canyon, cols, rows, &sound, 30);
        eprintln!(
            "CANYON_GPU {cols}x{rows} {w}x{h}: shaded={shaded}, exact_px={px_pct:.3}%, cell_exact={cell_exact_pct:.2}%, cell_tol2={cell_tol2_pct:.2}%, PSNR={psnr:.1} dB, cpu_cells={} gpu_sparse={}",
            cpu.len(), gpu.len()
        );
        eprintln!(
            "CANYON_TIMING {cols}x{rows}: CPU draw={cpu_ms:.3} ms, GPU-route CPU={route_ms:.3} ms ({:.1}x less); GPU frame: cells-only={cpu_gpu_ms:.3} ms, two-pass={gpu_ms:.3} ms",
            cpu_ms / route_ms.max(1e-6)
        );
        assert!(psnr >= 35.0, "canyon PSNR too low: {psnr:.1} dB");
        assert!(cell_tol2_pct >= 99.0, "canyon cell match (+/-2 LSB) too low: {cell_tol2_pct:.2}%");

        // show_fps-style overlay cell (flags & 1 != 0) must stay on top of Pass 1.
        let mut gpu_with_fps = gpu.clone();
        gpu_with_fps.push(DirectCell::new(cols / 2, rows / 2, '█', (12, 234, 56), Some((1, 2, 3)), 0));
        let mut fps_grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (fps_img, _) = scene_image(&mut pipeline, &mut fps_grid, &gpu_with_fps, Some(frame.clone()), w, h, None, 0);
        let px = (((cols / 2) as f64 + 0.5) * w as f64 / cols as f64) as usize;
        let py = h as usize - 1 - (((rows / 2) as f64 + 0.5) * h as f64 / rows as f64) as usize;
        let idx = (py * w as usize + px) * 4;
        assert_eq!(&fps_img[idx..idx + 3], &[12, 234, 56], "show_fps overlay must beat Pass 1");

        // Clipped redraw shades only the clipped cells and leaves outside untouched.
        let mut c = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let clip = [[0, 0, w / 3, h]];
        let (part, _) = scene_image(&mut pipeline, &mut c, &gpu, Some(frame.clone()), w, h, Some(&clip), 0);
        assert!(pipeline.last_horizon_cells() < shaded, "clip limits Pass 1: {} vs {}", pipeline.last_horizon_cells(), shaded);
        for py in 0..h as usize {
            for px in 0..w as usize {
                let i = (py * w as usize + px) * 4;
                if px < (w / 3) as usize {
                    assert_eq!(part[i..i + 4], got[i..i + 4], "canyon clipped pixel {px},{py}");
                } else {
                    assert_eq!(part[i..i + 4], [255, 0, 255, 255], "canyon pixel {px},{py} outside clip untouched");
                }
            }
        }
        let clips = multi_clip(w, h);
        let mut m = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (multi, _) = scene_image(&mut pipeline, &mut m, &gpu, Some(frame.clone()), w, h, Some(&clips), 0);
        let multi_cells = pipeline.last_horizon_cells();
        assert_multi_clip(&multi, &got, w, h, &clips, "canyon");
        eprintln!(
            "CANYON_HASH {cols}x{rows}: full={:016x} clipped={:016x} multi={:016x} multi_cells={multi_cells}",
            fnv64(&got), fnv64(&part), fnv64(&multi)
        );
    }
    // Shader failure cleanly falls back without GL errors.
    FORCE_SCENE_SHADER_FAILURE.with(|f| f.set(true));
    let mut broken = GpuPipeline::with_profile(true, RenderProfile::Reference).unwrap();
    assert!(!broken.ensure_scene(SceneKind::Canyon) && !broken.scene_ready(SceneKind::Canyon));
    FORCE_SCENE_SHADER_FAILURE.with(|f| f.set(false));
    let (_, gpu, frame) = canyon_both_ways(&canyon, 240, 68, &sound, (0.25, -0.15));
    let mut g = GpuGrid::with_profile(240, 68, 8., RenderProfile::Reference);
    let _ = scene_image(&mut broken, &mut g, &gpu, Some(frame), 960, 544, None, 0);
    assert_eq!(broken.last_horizon_cells(), 0);
}}

/// Real-GPU EGL equivalence test for `neon-avenue` Pass-1 cell-mesh engine vs
/// CPU polygon rasterizer reference.
#[test]
#[ignore = "Neon Avenue GLES3 cell-mesh shader on a real GPU versus CPU reference: fidelity and timings"]
fn neon_avenue_gpu_matches_cpu_reference() { unsafe {
    use crate::gpu_scene::SceneKind;
    use crate::interactive_matrix::Sound;
    use crate::scenes3d::tests::{busy_neon_avenue, neon_avenue_both_ways, neon_avenue_draw_ms};
    let _context = Sandbox::new();
    let city = busy_neon_avenue();
    let sound = Sound { bass: 0.75, treble: 0.55 };
    for (cols, rows, w, h) in [(240usize, 68usize, 1920, 1088), (936, 279, 2560, 1600)] {
        let (cpu, gpu, frame) = neon_avenue_both_ways(&city, cols, rows, &sound);
        let mut reference = GpuPipeline::with_profile(true, RenderProfile::Reference).unwrap();
        let mut a = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
        let (want, cpu_gpu_ms) = scene_image(&mut reference, &mut a, &cpu, None, w, h, None, 20);

        let mut pipeline = GpuPipeline::with_profile(true, RenderProfile::Clipped).unwrap();
        assert!(pipeline.ensure_scene(SceneKind::NeonAvenue), "neon-avenue shader compiles and links");
        let mut b = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (got, gpu_ms) = scene_image(&mut pipeline, &mut b, &gpu, Some(frame.clone()), w, h, None, 20);
        let shaded = pipeline.last_horizon_cells();
        assert_eq!(b.glyph_slots().len(), crate::gpu_scene::NEON_GLYPHS.len());
        assert!(b.glyph_slots().iter().all(|&s| s > 0), "neon-avenue glyphs seeded");

        let (psnr, px_pct, cell_exact_pct, cell_tol2_pct) =
            compare_scene_images(&want, &got, cols, rows, w as usize, h as usize);
        let (cpu_ms, route_ms) = neon_avenue_draw_ms(&city, cols, rows, &sound, 30);
        eprintln!(
            "NEON_AVENUE_GPU {cols}x{rows} {w}x{h}: shaded={shaded}, exact_px={px_pct:.3}%, cell_exact={cell_exact_pct:.2}%, cell_tol2={cell_tol2_pct:.2}%, PSNR={psnr:.1} dB, cpu_cells={} gpu_sparse={}",
            cpu.len(), gpu.len()
        );
        eprintln!(
            "NEON_AVENUE_TIMING {cols}x{rows}: CPU draw={cpu_ms:.3} ms, GPU-route CPU={route_ms:.3} ms ({:.1}x less); GPU frame: cells-only={cpu_gpu_ms:.3} ms, two-pass={gpu_ms:.3} ms",
            cpu_ms / route_ms.max(1e-6)
        );
        assert!(psnr >= 35.0, "neon-avenue PSNR too low: {psnr:.1} dB");
        assert!(cell_tol2_pct >= 98.5, "neon-avenue cell match (+/-2 LSB) too low: {cell_tol2_pct:.2}%");

        // Clipped redraw shades only the clipped cells and leaves outside untouched.
        let mut c = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let clip = [[0, 0, w / 3, h]];
        let (part, _) = scene_image(&mut pipeline, &mut c, &gpu, Some(frame.clone()), w, h, Some(&clip), 0);
        assert!(pipeline.last_horizon_cells() < shaded, "clip limits Pass 1: {} vs {}", pipeline.last_horizon_cells(), shaded);
        for py in 0..h as usize {
            for px in 0..w as usize {
                let i = (py * w as usize + px) * 4;
                if px < (w / 3) as usize {
                    assert_eq!(part[i..i + 4], got[i..i + 4], "neon-avenue clipped pixel {px},{py}");
                } else {
                    assert_eq!(part[i..i + 4], [255, 0, 255, 255], "neon-avenue pixel {px},{py} outside clip untouched");
                }
            }
        }
        let clips = multi_clip(w, h);
        let mut m = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (multi, _) = scene_image(&mut pipeline, &mut m, &gpu, Some(frame.clone()), w, h, Some(&clips), 0);
        let multi_cells = pipeline.last_horizon_cells();
        assert_multi_clip(&multi, &got, w, h, &clips, "neon-avenue");
        eprintln!(
            "NEON_AVENUE_HASH {cols}x{rows}: full={:016x} clipped={:016x} multi={:016x} multi_cells={multi_cells}",
            fnv64(&got), fnv64(&part), fnv64(&multi)
        );
    }
    // Shader failure cleanly falls back without GL errors.
    FORCE_SCENE_SHADER_FAILURE.with(|f| f.set(true));
    let mut broken = GpuPipeline::with_profile(true, RenderProfile::Reference).unwrap();
    assert!(!broken.ensure_scene(SceneKind::NeonAvenue) && !broken.scene_ready(SceneKind::NeonAvenue));
    FORCE_SCENE_SHADER_FAILURE.with(|f| f.set(false));
    let (_, gpu, frame) = neon_avenue_both_ways(&city, 240, 68, &sound);
    let mut g = GpuGrid::with_profile(240, 68, 8., RenderProfile::Reference);
    let _ = scene_image(&mut broken, &mut g, &gpu, Some(frame), 960, 544, None, 0);
    assert_eq!(broken.last_horizon_cells(), 0);
}}

/// Real-GPU EGL equivalence test for `abyss` three-subpass Pass-1 engine
/// (light shafts + sand floor lattice + ray-traced boulder sphere impostors)
/// versus CPU reference.
#[test]
#[ignore = "Abyss GLES3 three-subpass shader on a real GPU versus CPU reference: fidelity and timings"]
fn abyss_gpu_matches_cpu_reference() { unsafe {
    use crate::gpu_scene::{GpuSceneFrame, SceneKind};
    use crate::interactive_matrix::Sound;
    use crate::scenes3d::tests::{abyss_both_ways, abyss_draw_ms, busy_abyss};
    let _context = Sandbox::new();
    let abyss = busy_abyss();
    let sound = Sound { bass: 0.7, treble: 0.55 };
    let gaze = (0.15, 0.42);
    for (cols, rows, w, h) in [(240usize, 68usize, 1920, 1088), (936, 279, 2560, 1600)] {
        let (cpu, gpu, frame) = abyss_both_ways(&abyss, cols, rows, &sound, gaze);
        let GpuSceneFrame::Abyss(af) = frame.as_ref() else { panic!("expected AbyssGpuFrame") };
        let rock_count = af.rock_texels.len() / 4;
        assert!(af.sand_index_count > 0, "abyss sand mesh present");
        assert!(rock_count > 0, "abyss visible boulders present");
        assert!(af.shaft_columns.len() >= 2 && af.shaft_top > 0, "abyss light shafts present");

        let mut reference = GpuPipeline::with_profile(true, RenderProfile::Reference).unwrap();
        let mut a = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Reference);
        let (want, cpu_gpu_ms) = scene_image(&mut reference, &mut a, &cpu, None, w, h, None, 20);

        let mut pipeline = GpuPipeline::with_profile(true, RenderProfile::Clipped).unwrap();
        assert!(pipeline.ensure_scene(SceneKind::Abyss), "abyss shaders compile and link");
        let mut b = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (got, gpu_ms) = scene_image(&mut pipeline, &mut b, &gpu, Some(frame.clone()), w, h, None, 20);
        let shaded = pipeline.last_horizon_cells();
        assert_eq!(b.glyph_slots().len(), crate::gpu_scene::ABYSS_GLYPHS.len());
        assert!(b.glyph_slots().iter().all(|&s| s > 0), "abyss glyphs seeded");

        let (psnr, px_pct, cell_exact_pct, cell_tol2_pct) =
            compare_scene_images(&want, &got, cols, rows, w as usize, h as usize);
        let (cpu_ms, route_ms) = abyss_draw_ms(&abyss, cols, rows, &sound, 30);
        eprintln!(
            "ABYSS_GPU {cols}x{rows} {w}x{h}: shaded={shaded}, rocks={rock_count}, sand_tris={}, exact_px={px_pct:.3}%, cell_exact={cell_exact_pct:.2}%, cell_tol2={cell_tol2_pct:.2}%, PSNR={psnr:.1} dB, cpu_cells={} gpu_sparse={}",
            af.sand_index_count / 3, cpu.len(), gpu.len()
        );
        eprintln!(
            "ABYSS_TIMING {cols}x{rows}: CPU draw={cpu_ms:.3} ms, GPU-route CPU={route_ms:.3} ms ({:.1}x less); GPU frame: cells-only={cpu_gpu_ms:.3} ms, two-pass={gpu_ms:.3} ms",
            cpu_ms / route_ms.max(1e-6)
        );
        assert!(psnr >= 35.0, "abyss PSNR too low: {psnr:.1} dB");
        assert!(cell_tol2_pct >= 99.0, "abyss cell match (+/-2 LSB) too low: {cell_tol2_pct:.2}%");

        // show_fps-style overlay cells (flags & 1 != 0) must beat Pass 1 over both shafts and floor.
        let mut gpu_with_fps = gpu.clone();
        let fps_cells = [(cols / 2, rows / 6), (cols / 2, rows * 3 / 4)];
        for &(cx, cy) in &fps_cells {
            gpu_with_fps.push(DirectCell::new(cx, cy, '█', (12, 234, 56), Some((1, 2, 3)), 0));
        }
        let mut fps_grid = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (fps_img, _) = scene_image(&mut pipeline, &mut fps_grid, &gpu_with_fps, Some(frame.clone()), w, h, None, 0);
        for &(cx, cy) in &fps_cells {
            let px = ((cx as f64 + 0.5) * w as f64 / cols as f64) as usize;
            let py = h as usize - 1 - ((cy as f64 + 0.5) * h as f64 / rows as f64) as usize;
            let idx = (py * w as usize + px) * 4;
            assert_eq!(&fps_img[idx..idx + 3], &[12, 234, 56], "show_fps overlay at ({cx},{cy}) must beat Pass 1");
        }

        // Clipped redraw shades only the clipped cells and leaves outside untouched.
        let mut c = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let clip = [[0, 0, w / 3, h]];
        let (part, _) = scene_image(&mut pipeline, &mut c, &gpu, Some(frame.clone()), w, h, Some(&clip), 0);
        assert!(pipeline.last_horizon_cells() < shaded, "clip limits Pass 1: {} vs {}", pipeline.last_horizon_cells(), shaded);
        for py in 0..h as usize {
            for px in 0..w as usize {
                let i = (py * w as usize + px) * 4;
                if px < (w / 3) as usize {
                    assert_eq!(part[i..i + 4], got[i..i + 4], "abyss clipped pixel {px},{py}");
                } else {
                    assert_eq!(part[i..i + 4], [255, 0, 255, 255], "abyss pixel {px},{py} outside clip untouched");
                }
            }
        }
        let clips = multi_clip(w, h);
        let mut m = GpuGrid::with_profile(cols, rows, 8., RenderProfile::Clipped);
        let (multi, _) = scene_image(&mut pipeline, &mut m, &gpu, Some(frame.clone()), w, h, Some(&clips), 0);
        let multi_cells = pipeline.last_horizon_cells();
        assert_multi_clip(&multi, &got, w, h, &clips, "abyss");
        eprintln!(
            "ABYSS_HASH {cols}x{rows}: full={:016x} clipped={:016x} multi={:016x} multi_cells={multi_cells}",
            fnv64(&got), fnv64(&part), fnv64(&multi)
        );
    }
    // Shader failure cleanly falls back without GL errors.
    FORCE_SCENE_SHADER_FAILURE.with(|f| f.set(true));
    let mut broken = GpuPipeline::with_profile(true, RenderProfile::Reference).unwrap();
    assert!(!broken.ensure_scene(SceneKind::Abyss) && !broken.scene_ready(SceneKind::Abyss));
    FORCE_SCENE_SHADER_FAILURE.with(|f| f.set(false));
    let (_, gpu, frame) = abyss_both_ways(&abyss, 240, 68, &sound, gaze);
    let mut g = GpuGrid::with_profile(240, 68, 8., RenderProfile::Reference);
    let _ = scene_image(&mut broken, &mut g, &gpu, Some(frame), 960, 544, None, 0);
    assert_eq!(broken.last_horizon_cells(), 0);
}}

#[test]
#[ignore="dense CellPlane handoff produces bit-identical GPU pixels to DirectCell fill_cells"]
fn dense_cell_plane_handoff_matches_direct_cell_pixels(){unsafe{
    use crate::frame_handoff::{CellPlane, GlyphTable};
    use crate::interactive_tunnel::Raster;
    let _context=Sandbox::new();
    let(cols,rows)=(96usize,36usize);
    let mut ref_pipe=GpuPipeline::with_profile(true,RenderProfile::Clipped).unwrap();
    let mut cand_pipe=GpuPipeline::with_profile(true,RenderProfile::Clipped).unwrap();
    let mut ref_grid=GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped);
    let mut cand_grid=GpuGrid::with_profile(cols,rows,8.,RenderProfile::Clipped);
    let mut r_ref=Raster::new(cols,rows);
    let mut r_cand=Raster::new(cols,rows);
    let mut table=GlyphTable::new();
    let mut plane=CellPlane::default();
    let mut cells=Vec::new();
    let mut tiles_ref=Vec::new();
    let mut tiles_cand=Vec::new();
    // Mix ASCII, Latin-1 ('·'), Block/Box/Geometric, Braille, spaces, AND >256
    // unique Unicode glyphs (step 3) to exercise hi-slot handling, FPS overlay,
    // resize/atlas-reset, and multi-frame buffer swapping.
    let base_glyphs=[' ','·','█','▓','▒','░','─','│','╔','╗','▬','▪','●','⣿','✦','A','Z','#','~','≈'];
    let overlay_cells:Vec<DirectCell>="FPS 120".chars().enumerate().map(|(x,ch)|
        DirectCell::new(x,rows-1,ch,(0xee,0xee,0xee),Some((0,0,0)),0)
    ).collect();
    for step in 0..6usize {
        let(w,h)=if step<4{(768,576)}else{(771,579)};
        gl::Viewport(0,0,w,h);
        ref_grid.set_size(w,h,1.);
        cand_grid.set_size(w,h,1.);
        for y in 0..rows {
            for x in 0..cols {
                let idx=y*cols+x;
                if step==2 && (idx%7)==0 {continue;}
                let ch=if step==3 && idx<320 {
                    char::from_u32(0x100+idx as u32).unwrap()
                } else {
                    base_glyphs[(idx+step*5)%base_glyphs.len()]
                };
                let color=if ch==' ' && (idx+step)%2==0 {(0,0,0)} else {(((x*7+step*13)%256) as u8,((y*11+step*3)%256) as u8,((idx+step*19)%256) as u8)};
                let z=1.0+(idx%5) as f32;
                r_ref.dot(x as i32,y as i32,z,ch,color);
                r_cand.dot(x as i32,y as i32,z,ch,color);
            }
        }
        assert!(r_cand.is_dense_for_plane(),"test frame must be dense");
        r_ref.recycle_visible(&mut cells);
        r_cand.recycle_visible_to_plane(&mut plane,&mut table);
        let overlay:&[DirectCell]=if step%2==1{&overlay_cells}else{&[]};
        ref_grid.fill_with_overlay(&cells,overlay).unwrap();
        cand_grid.fill_from_plane(&mut plane,table.entries(),overlay).unwrap();
        let has_ref=ref_grid.damage_tiles_into(&mut tiles_ref);
        let has_cand=cand_grid.damage_tiles_into(&mut tiles_cand);
        assert_eq!(has_ref,has_cand,"damage availability step {step}");
        if has_ref {assert_eq!(tiles_ref,tiles_cand,"damage tiles step {step}");}
        gl::ClearColor(0.,0.,0.,1.);gl::Clear(gl::COLOR_BUFFER_BIT);
        ref_pipe.draw(&mut ref_grid,true,true,None);
        let mut expected=vec![0u8;w as usize*h as usize*4];
        gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,expected.as_mut_ptr().cast());
        gl::ClearColor(0.,0.,0.,1.);gl::Clear(gl::COLOR_BUFFER_BIT);
        cand_pipe.draw(&mut cand_grid,true,true,None);
        let mut got=vec![0u8;w as usize*h as usize*4];
        gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,got.as_mut_ptr().cast());
        assert_eq!(gl::GetError(),gl::NO_ERROR,"GL error step {step}");
        assert_pixels_equal(&[expected],&[got],&format!("CellPlane vs DirectCell step {step}"));
    }
}}

/// Cells wider than 64 px give an atlas with fewer, non-default columns; the
/// glyph lookup must still land on the right atlas tile.
#[test]
#[ignore="large cells: atlas column layout keeps exact glyph pixels"]
fn large_cell_glyphs_keep_exact_pixels(){unsafe{
    let _context=Sandbox::new();
    let mut pipeline=GpuPipeline::with_profile(true,RenderProfile::Reference).unwrap();
    let(cols,rows,w,h)=(12usize,6usize,1300,700);
    let mut grid=GpuGrid::with_profile(cols,rows,40.,RenderProfile::Reference);
    let cells:Vec<DirectCell>=(0..cols*rows).map(|i|DirectCell::new(
        i%cols,i/cols,char::from_u32(0x41+i as u32).unwrap(),((i*37%251) as u8,200,90),if i%5==0{Some((10,20,30))}else{None},0,
    )).collect();
    gl::Viewport(0,0,w,h);gl::ClearColor(0.,0.,0.,0.);gl::Clear(gl::COLOR_BUFFER_BIT);
    grid.set_size(w,h,1.);
    assert!(grid.atlas_cols<(cols*rows) as i32,"glyphs span several atlas rows: {} columns",grid.atlas_cols);
    grid.fill(&cells).unwrap();let _=grid.damage_tiles();
    pipeline.draw(&mut grid,true,true,None);
    let mut pixels=vec![0u8;w as usize*h as usize*4];
    gl::ReadPixels(0,0,w,h,gl::RGBA,gl::UNSIGNED_BYTE,pixels.as_mut_ptr().cast());
    assert_eq!(gl::GetError(),gl::NO_ERROR);
    let lit=pixels.chunks(4).filter(|p|p[1]>150).count();
    assert!(lit>10_000,"glyphs drawn: {lit}");
    eprintln!("LARGE_CELL_HASH atlas_cols={} lit={lit} hash={:016x}",grid.atlas_cols,fnv64(&pixels));
}}
