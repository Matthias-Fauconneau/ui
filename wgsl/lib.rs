pub fn wgsl(names: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
	let out_dir = std::env::var("OUT_DIR")?;
	let emulation = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
		Ok("x86_64") => "elf_x86_64",
		Ok("aarch64") => "aarch64linux",
		Ok("arm") => "armelf_linux_eabi",
		Ok("riscv64") => "elf64lriscv",
		Ok(other) => panic!("Unsupported target architecture for SPIR-V embedding: {other}"),
		Err(e) => panic!("Missing CARGO_CFG_TARGET_ARCH: {e}"),
	};
	for name in names {
		println!("cargo:rerun-if-changed=src/{name}.wgsl");
		let ref source = std::fs::read_to_string(format!("src/{name}.wgsl"))?;
		let ref module = naga::front::wgsl::parse_str(source)?;
		pub fn default<T: Default>() -> T { Default::default() }
		let ref spv = format!("{name}.spv");
		use naga::back::spv::*;
		std::fs::write(&format!("{out_dir}/{spv}"), bytemuck::cast_slice(&write_vec(module, &naga::valid::Validator::new(default(), naga::valid::Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY | naga::valid::Capabilities::TEXTURE_AND_SAMPLER_BINDING_ARRAY_NON_UNIFORM_INDEXING).validate(module)?, &Options{lang_version: (1, 5), flags: Options::default().flags|WriterFlags::DEBUG, ..default()}, None)?))?;
		let ref o = format!("{spv}.o");
		let obj_path = format!("{out_dir}/{o}");
		assert!(std::process::Command::new("ld")
			.current_dir(&out_dir)
			.args(["-m", emulation, "-r", "-b", "binary", "-o", o, spv])
			.status()?.success());
		let lib_name = format!("ui_wgsl_{name}");
		let lib_path = format!("{out_dir}/lib{lib_name}.a");
		let _ = std::fs::remove_file(&lib_path);
		assert!(std::process::Command::new("ar").args(["rcs", &lib_path, &obj_path]).status()?.success());
		println!("cargo:rustc-link-search=native={out_dir}");
		println!("cargo:rustc-link-lib=static={lib_name}");
	}
	Ok(())
}
