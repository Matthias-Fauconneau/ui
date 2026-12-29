fn target_tool(prefix: &str, target: &str, fallback: &str) -> String {
	let hyphen_key = format!("{prefix}_{target}");
	let underscore_key = format!("{prefix}_{}", target.replace('-', "_"));
	std::env::var(&hyphen_key)
		.or_else(|_| std::env::var(&underscore_key))
		.or_else(|_| std::env::var(prefix))
		.unwrap_or_else(|_| fallback.to_string())
}

pub fn wgsl(names: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
	let target = std::env::var("TARGET").unwrap_or_default();
	let host = std::env::var("HOST").unwrap_or_default();
	let is_cross = !target.is_empty() && !host.is_empty() && target != host;
	let out_dir = std::env::var("OUT_DIR")?;
	for name in names {
		println!("cargo:rerun-if-changed=src/{name}.wgsl");
		let ref source = std::fs::read_to_string(format!("src/{name}.wgsl"))?;
		let ref module = naga::front::wgsl::parse_str(source)?;
		pub fn default<T: Default>() -> T { Default::default() }
		let ref spv = format!("{name}.spv");
		use naga::back::spv::*;
		std::fs::write(&format!("{out_dir}/{spv}"), bytemuck::cast_slice(&write_vec(module, &naga::valid::Validator::new(default(), default()).validate(module)?, &Options{flags: Options::default().flags|WriterFlags::DEBUG, ..default()}, None)?))?;
		let ref o = format!("{spv}.o");
		let obj_path = format!("{out_dir}/{o}");
		if is_cross {
			let asm_path = format!("{out_dir}/{name}_spv.S");
			let spv_path = format!("{out_dir}/{spv}").replace('\\', "\\\\");
			let asm = format!(
				".section .rodata,\"a\"\n\
				 .balign 4\n\
				 .global _binary_{name}_spv_start\n\
				 .global _binary_{name}_spv_end\n\
				 _binary_{name}_spv_start:\n\
				 .incbin \"{spv_path}\"\n\
				 _binary_{name}_spv_end:\n"
			);
			std::fs::write(&asm_path, asm)?;
			let cc = target_tool("CC", &target, "cc");
			let cflags = std::env::var(format!("CFLAGS_{target}"))
				.or_else(|_| std::env::var(format!("CFLAGS_{}", target.replace('-', "_"))))
				.unwrap_or_default();
			let mut cmd = std::process::Command::new(cc);
			for flag in cflags.split_whitespace() {
				cmd.arg(flag);
			}
			assert!(cmd.args(["-c", &asm_path, "-o", &obj_path]).status()?.success());
		} else {
			assert!(std::process::Command::new("objcopy").current_dir(&out_dir).args(["-I","binary","-O","elf64-x86-64","--set-section-alignment",".data=4", spv, o]).spawn().unwrap().wait().unwrap().success());
		}
		let lib_name = format!("ui_wgsl_{name}");
		let lib_path = format!("{out_dir}/lib{lib_name}.a");
		let _ = std::fs::remove_file(&lib_path);
		let ar = if is_cross { target_tool("AR", &target, "ar") } else { "ar".to_string() };
		assert!(std::process::Command::new(&ar).args(["rcs", &lib_path, &obj_path]).status()?.success());
		println!("cargo:rustc-link-search=native={out_dir}");
		println!("cargo:rustc-link-lib=static={lib_name}");
	}
	Ok(())
}