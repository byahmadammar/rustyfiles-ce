//! Floating-point exceptions stay switched off, whatever other code in the process does.
//!
//! WHY (Discord, 2026-12-17, 1.2.2: "hovering Open with or Tags crashes the whole program"; no `crash.log`, and Windows' own record
//! named `rustyfiles.exe` with exception code `0xc0000090`, a floating-point invalid operation). A program starts with these
//! exceptions masked: a calculation that goes wrong (zero by zero, the root of a negative number) gives a "not a number" and the
//! code goes on, which is what every line of ours counts on. The mask is a setting of the THREAD, though, and code that Windows
//! loads into a program may change it: an add-on of another program's right-click menu, a printer or scanner driver, anything
//! built with a tool whose run-time switches the exceptions on. From then on the first such calculation on that thread, ours or
//! anyone's, ends the program. It cannot be found by reading our code (nothing in it is wrong) and not by looking for the add-on
//! (it is on the reporter's PC), so it is taken away where it shows: a handler that Windows asks before anything else sees a
//! floating-point exception, switches the exceptions off again for that thread and lets the calculation run once more, this time
//! giving its "not a number". One handler covers every thread, and it costs nothing until such an exception happens.
//!
//! Only on x86-64: Windows on ARM does not deliver these exceptions.

/// Installs the handler, once per process. Call it first thing in every program of ours that loads shell code.
pub fn install() {
    #[cfg(target_arch = "x86_64")]
    imp::install();
}

/// How many floating-point exceptions were taken away since the start (for a test and for a look from outside).
pub fn taken_away() -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        imp::HITS.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

/// Whether an exception code is one of the floating-point ones: the seven single ones (denormal operand to underflow) and the two
/// "several at once" codes the vector instructions give. Pure.
pub fn is_float_exception(code: u32) -> bool {
    matches!(code, 0xC000_008D..=0xC000_0093 | 0xC000_02B4 | 0xC000_02B5)
}

/// The vector unit's control word with every exception masked and the exception marks of the failed calculation cleared; the
/// rounding and the other settings stay as they were. Pure.
pub fn masked_csr(csr: u32) -> u32 {
    (csr | 0x1F80) & !0x3F
}

/// The old floating-point unit's control and status words with every exception masked and none pending. Pure.
pub fn masked_x87(control: u16, status: u16) -> (u16, u16) {
    (control | 0x3F, status & !0x80FF)
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use std::sync::Once;
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS,
    };

    pub(super) static HITS: AtomicU32 = AtomicU32::new(0);

    /// "Carry on from where it stopped, with the context as it is now" / "not mine, ask the next handler".
    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;

    pub(super) fn install() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: the handler is a plain function that lives as long as the process; it is never removed.
            let handle = unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
            if handle.is_null() {
                log::warn!("fp guard: the handler could not be installed; a floating-point exception switched on by other code would end the program");
            }
        });
    }

    /// Called by Windows on the thread where an exception happened, before any other handler. Touches nothing but the thread's own
    /// saved state, and only for a floating-point exception.
    unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows hands valid pointers for the time of the call; each is checked for null all the same.
        unsafe {
            let Some(info) = info.as_ref() else {
                return CONTINUE_SEARCH;
            };
            let (Some(record), Some(ctx)) =
                (info.ExceptionRecord.as_ref(), info.ContextRecord.as_mut())
            else {
                return CONTINUE_SEARCH;
            };
            let code = record.ExceptionCode.0 as u32;
            if !super::is_float_exception(code) {
                return CONTINUE_SEARCH;
            }
            let before = (
                ctx.MxCsr,
                ctx.Anonymous.FltSave.MxCsr,
                ctx.Anonymous.FltSave.ControlWord,
                ctx.Anonymous.FltSave.StatusWord,
            );
            ctx.MxCsr = super::masked_csr(ctx.MxCsr);
            ctx.Anonymous.FltSave.MxCsr = super::masked_csr(ctx.Anonymous.FltSave.MxCsr);
            let (control, status) = super::masked_x87(
                ctx.Anonymous.FltSave.ControlWord,
                ctx.Anonymous.FltSave.StatusWord,
            );
            ctx.Anonymous.FltSave.ControlWord = control;
            ctx.Anonymous.FltSave.StatusWord = status;
            let after = (
                ctx.MxCsr,
                ctx.Anonymous.FltSave.MxCsr,
                ctx.Anonymous.FltSave.ControlWord,
                ctx.Anonymous.FltSave.StatusWord,
            );
            // Everything was masked already and it still happened: not a case this handler can cure, and saying "carry on" would
            // come back here for ever. The next handler (and Windows' crash record) gets it.
            if before == after {
                return CONTINUE_SEARCH;
            }
            // (said once, from a thread of its own: this one stands in the middle of a calculation)
            if HITS.fetch_add(1, Ordering::Relaxed) == 0 {
                let address = record.ExceptionAddress as usize;
                let _ = std::thread::Builder::new().name("fp guard note".into()).spawn(move || {
                    log::warn!(
                        "fp guard: other code loaded into this program switched floating-point exceptions on (exception {code:#x} at {address:#x}); switched off again for that thread, the program goes on"
                    );
                });
            }
            CONTINUE_EXECUTION
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_float_exception, masked_csr, masked_x87};

    #[test]
    fn only_the_floating_point_codes_are_taken() {
        assert!(
            is_float_exception(0xC000_0090),
            "invalid operation: the reported crash"
        );
        assert!(
            is_float_exception(0xC000_008E)
                && is_float_exception(0xC000_0093)
                && is_float_exception(0xC000_02B4)
                && is_float_exception(0xC000_02B5)
        );
        assert!(
            !is_float_exception(0xC000_0005),
            "an access violation is a real fault"
        );
        assert!(
            !is_float_exception(0xC000_00FD) && !is_float_exception(0xC000_0094),
            "a stack overflow and an integer division by zero too"
        );
    }

    #[test]
    fn masking_keeps_the_rounding_and_clears_the_marks() {
        // (0x1F80 is how a thread starts; 0x6000 is "round towards zero")
        assert_eq!(masked_csr(0x1F80), 0x1F80);
        assert_eq!(
            masked_csr(0x1D00 | 0x6000 | 0x01),
            0x1F80 | 0x6000,
            "the invalid-operation mask is back, its mark is gone, the rounding stays"
        );
        assert_eq!(masked_x87(0x0372, 0x8081), (0x037F, 0x0000));
    }

    /// The real thing: with the exceptions switched on for this thread, as a foreign add-on leaves them, zero divided by zero ends a
    /// program. With the handler it gives "not a number", the thread has its masks back and the program goes on.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_calculation_under_switched_on_exceptions_goes_on_as_not_a_number() {
        fn csr() -> u32 {
            let mut v = 0u32;
            // SAFETY: stores the control word of the vector unit into `v`.
            unsafe { core::arch::asm!("stmxcsr [{}]", in(reg) &mut v, options(nostack)) };
            v
        }
        super::install();
        let before = super::taken_away();
        let unmasked: u32 = csr() & !0x1F80;
        // SAFETY: loads a valid control word (the current one without the masks); the handler under test puts them back.
        unsafe { core::arch::asm!("ldmxcsr [{}]", in(reg) &unmasked, options(nostack, readonly)) };
        let nan = std::hint::black_box(0.0f64) / std::hint::black_box(0.0f64);
        let root = std::hint::black_box(-1.0f32).sqrt();
        assert!(nan.is_nan() && root.is_nan());
        assert_eq!(csr() & 0x1F80, 0x1F80, "the thread has its masks back");
        assert!(super::taken_away() > before);
    }
}
