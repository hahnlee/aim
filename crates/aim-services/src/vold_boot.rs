//! Init's IVold calls through servicemanager.
use aim_binder_host::local::{LocalProcess, Strong};
use aim_binder_host::parcel::{BAD_VALUE, Binder, Parcel, Reader, Result as ParcelResult};
use aim_service_aidl::{ReadParcelable, android_os_iservicemanager as sm};
use std::{sync::Arc, time::Duration};

const SERVICE_WITH_METADATA: i32 = 0;
/// libbinder's `UNEXPECTED_NULL` status.
const UNEXPECTED_NULL: i32 = -2147483640;

fn present(r: &mut Reader<'_>) -> ParcelResult<()> {
    match r.read_i32()? {
        0 => Err(UNEXPECTED_NULL),
        _ => Ok(()),
    }
}

/// A structured parcelable: its size, which includes the size's own
/// four bytes, then its fields; fields past the ones `read` reads are
/// skipped, as a reader of an older version skips them.
fn parcelable<T>(
    r: &mut Reader<'_>,
    read: impl FnOnce(&mut Reader<'_>) -> ParcelResult<T>,
) -> ParcelResult<T> {
    let start = r.position();
    let size = r.read_i32()?;
    let end = start
        .checked_add(usize::try_from(size).map_err(|_| BAD_VALUE)?)
        .filter(|&end| end >= r.position() && end - r.position() <= r.remaining())
        .ok_or(BAD_VALUE)?;
    let value = read(r)?;
    if r.position() > end {
        return Err(BAD_VALUE);
    }
    r.set_position(end);
    Ok(value)
}

struct Found(Option<Binder>);

impl ReadParcelable for Found {
    fn read_from(r: &mut Reader<'_>) -> ParcelResult<Self> {
        match r.read_i32()? {
            SERVICE_WITH_METADATA => {
                present(r)?;
                // `isLazyService` only decides libbinder's caching.
                parcelable(r, |r| r.read_binder()).map(Found)
            }
            // `accessor`.
            _ => Err(BAD_VALUE),
        }
    }
}

/// The five argument-free IVold calls from pinned Android 16 init and vdc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoldBoot {
    MarkBootAttempt,
    PrepareCheckpoint,
    EarlyBootEnded,
    Enable,
    User0,
}

impl VoldBoot {
    pub fn run(self, server: &aim_binder_host::server::Server) -> Result<(), String> {
        self.run_on(server.driver())
    }

    fn run_on(self, driver: &Arc<aim_binder_driver::Driver>) -> Result<(), String> {
        use aim_binder_driver::{Credentials, Device};
        let (code, euid) = match self {
            Self::MarkBootAttempt => (61, 1000),
            Self::PrepareCheckpoint => (58, 1000),
            Self::EarlyBootEnded => (66, 1000),
            Self::Enable => (37, 0),
            Self::User0 => (38, 0),
        };
        let client = LocalProcess::open(
            driver,
            Device::Binder,
            Credentials {
                pid: 1,
                euid,
                security_context: Some("u:r:init:s0".into()),
            },
        );
        let result = self.call(&client, code);
        client
            .shutdown()
            .map_err(|e| format!("IVold client shutdown: {e}"))?;
        result
    }

    fn call(self, client: &LocalProcess, code: u32) -> Result<(), String> {
        // vdc.cpp getServiceAggressive uses the same policy with or without --wait.
        for _ in 0..5000 {
            if let Some(vold) = lookup_service2(client, "vold", sm::CHECK_SERVICE2)? {
                let mut data = Parcel::new();
                data.write_interface_token("android.os.IVold");
                let result = vold
                    .transact(code, &data, false)
                    .map_err(|e| format!("IVold {self:?}: {e}"))?;
                return result
                    .reader()
                    .read_exception()
                    .map_err(|e| format!("IVold reply: {e}"))?
                    .map_err(|e| format!("IVold {self:?}: {e:?}"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("vold did not register".into())
    }
}
fn lookup_service2(
    process: &LocalProcess,
    name: &str,
    code: u32,
) -> Result<Option<Strong>, String> {
    let mut data = Parcel::new();
    sm::GetService2 {
        name: Some(name.into()),
    }
    .write(&mut data);
    let reply = process
        .transact(0, code, &data, false)
        .map_err(|s| format!("servicemanager: {s}"))?;
    match sm::read_get_service2_reply::<Found>(&mut reply.reader())
        .map_err(|s| format!("{name}: {s}"))?
    {
        Ok(Some(Found(Some(Binder::Handle(handle))))) => Ok(Some(process.strong(handle))),
        Ok(Some(Found(None))) => Ok(None),
        Ok(Some(Found(Some(Binder::Local(_))))) => Err(format!("{name}: a node of this process")),
        Ok(None) => Err(format!("{name}: no Service")),
        Err(e) => Err(format!("{name}: {e:?}")),
    }
}
