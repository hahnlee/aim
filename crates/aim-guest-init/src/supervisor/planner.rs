//! Which processes a service's state asks for.

use super::*;

/// Everything besides the service definition a launch needs.
pub struct Planner {
    pub layout: Layout,
    pub map: PathMap,
    pub ids: IdResolver,
    pub vendor_api_level: u32,
    /// init's environment: `PATH` then `export`s, in order.
    pub env: Vec<(String, String)>,
    /// init's own `setrlimit`s, inherited by every service.
    pub rlimits: Vec<aim_android_init::rc::Rlimit>,
    pub task_profiles: crate::task_profiles::TaskProfiles,
    /// `boot_clock` zero (for `ro.boottime.*`).
    pub boot_epoch: Instant,
}

/// `_PATH_DEFPATH`, which first-stage init exports as `PATH`.
pub const DEFAULT_PATH: &str = "/product/bin:/apex/com.android.runtime/bin:/apex/com.android.art/bin:/system_ext/bin:/system/bin:/system/xbin:/odm/bin:/vendor/bin:/vendor/xbin";

impl Planner {
    pub fn set_env(&mut self, name: &str, value: &str) {
        if let Some(entry) = self.env.iter_mut().find(|(k, _)| k == name) {
            entry.1 = value.to_string();
        } else {
            self.env.push((name.to_string(), value.to_string()));
        }
    }

    /// Publishes `env` in the layout's environ file, replaced whole.
    pub fn write_env(&self) -> Result<(), String> {
        let path = self.layout.environ_file();
        let text: String = self.env.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, text).map_err(|e| format!("{}: {e}", temp.display()))?;
        std::fs::rename(&temp, &path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// `Service::Start` up to `fork`: argument expansion, the program
    /// check, descriptors, environment and credentials.
    pub fn plan(
        &self,
        record: &ServiceRecord,
        properties: &dyn PropertyLookup,
    ) -> Result<LaunchSpec, String> {
        let def = &record.def;
        let mut argv = Vec::with_capacity(def.args.len());
        for (index, arg) in def.args.iter().enumerate() {
            // ExpandArgsAndExecv expands every argument but the program.
            if index == 0 {
                argv.push(arg.clone());
                continue;
            }
            argv.push(
                expand_props(arg, properties, self.vendor_api_level)
                    .map_err(|e| format!("Could not expand argument '{arg}': {e}"))?,
            );
        }
        let program = argv.first().ok_or("service has no program")?;
        let resolved = self.map.resolve(program, true)?;
        if !resolved.host.is_file() {
            return Err(format!(
                "Cannot find '{program}': No such file or directory"
            ));
        }
        let generation = record.starts + 1;
        let mut fd = FIRST_DESCRIPTOR_FD;
        let mut sockets = Vec::new();
        for socket in &def.sockets {
            sockets.push(SocketSpec {
                name: socket.name.clone(),
                socket_type: socket.socket_type,
                passcred: socket.passcred,
                listen: socket.listen,
                perm: socket.perm,
                uid: socket.uid.as_ref().map_or(0, |id| id.id),
                gid: socket.gid.as_ref().map_or(0, |id| id.id),
                host_path: self.layout.socket_dir().join(&socket.name),
                env_name: descriptor_env_name("ANDROID_SOCKET_", &socket.name),
                fd,
            });
            fd += 1;
        }
        let mut files = Vec::new();
        for file in &def.files {
            let resolved = self.map.resolve(&file.name, true)?;
            files.push(FileSpec {
                guest: file.name.clone(),
                host: resolved.host,
                mode: file.mode,
                env_name: descriptor_env_name("ANDROID_FILE_", &file.name),
                fd,
            });
            fd += 1;
        }
        let mut env = self.env.clone();
        for (key, value) in &def.environment {
            if let Some(entry) = env.iter_mut().find(|(k, _)| k == key) {
                entry.1 = value.clone();
            } else {
                env.push((key.clone(), value.clone()));
            }
        }
        for socket in &sockets {
            env.push((socket.env_name.clone(), socket.fd.to_string()));
        }
        for file in &files {
            env.push((file.env_name.clone(), file.fd.to_string()));
        }
        let (uid, gid, groups, seclabel) = match &record.exec_identity {
            Some((uid, gid, groups, seclabel)) => (*uid, *gid, groups.clone(), seclabel.clone()),
            None => (
                def.uid(),
                def.gid(),
                def.supplementary_groups.iter().map(|g| g.id).collect(),
                def.seclabel.clone(),
            ),
        };
        let mut rlimits = self.rlimits.clone();
        for limit in &def.rlimits {
            rlimits.retain(|l| l.resource != limit.resource);
            rlimits.push(*limit);
        }
        let file_stem = sanitize(&def.name);
        let identity = Identity {
            service: def.name.clone(),
            uid,
            gid,
            groups,
            capabilities: Capabilities::for_service(uid, def.capabilities),
            seclabel: seclabel.unwrap_or_default(),
            priority: def.priority,
            oom_score_adjust: def.oom_score_adjust,
            rlimits,
        };
        let origin = record.origin;
        let (namespace, remembered) = crate::service_namespace::plan(
            &self.layout,
            &def.name,
            &argv[0],
            origin,
            if origin == crate::service_namespace::LaunchOrigin::Service {
                record.mount_namespace.get()
            } else {
                None
            },
        )?;
        if remembered.is_some() {
            record.mount_namespace.set(remembered);
        }
        Ok(LaunchSpec {
            service: def.name.clone(),
            origin,
            mount_namespace: namespace,
            generation,
            argv,
            env,
            sockets,
            files,
            identity,
            spawn_forks: properties
                .property(&format!("ro.vendor.aim.fork.{}", def.name))
                .as_deref()
                == Some("spawn"),
            cgroups: self.task_profiles.resolve(&def.task_profiles, &self.map),
            identity_file: self
                .layout
                .identity_dir()
                .join(format!("{file_stem}.{generation}")),
            log_file: self.layout.logs_dir().join(format!("{file_stem}.log")),
        })
    }

    pub(super) fn socket_host_path(&self, name: &str) -> PathBuf {
        self.layout.socket_dir().join(name)
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-@".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}
