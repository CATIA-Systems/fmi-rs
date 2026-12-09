use std::ffi::c_void;
use std::slice::from_raw_parts_mut;
use std::sync::Arc;

use crate::Error;
use crate::fmi3::types::{fmi3Status, fmi3ValueReference};
use crate::sim::SimulationSliceExt;
use crate::sim::solver::{Model, Solver, SolverFactory};
use crate::sundials::ida::{
    IDA_NORMAL, IDA_ROOT_RETURN, IDA_SUCCESS, IDA_TSTOP_RETURN, IDACreate, IDAFree, IDAInit,
    IDAReInit, IDARootInit, IDASVtolerances, IDASetUserData, IDASolve,
};
use crate::sundials::ida_ls::{IDASetJacFn, IDASetLinearSolver};
use crate::sundials::nvector_serial::N_VNew_Serial;
use crate::sundials::solver::SundialsStatusExt;
use crate::sundials::sundials_context::{SUNContext_Create, SUNContext_Free};
use crate::sundials::sundials_linearsolver::{SUNLinSolFree, SUNLinearSolver};
use crate::sundials::sundials_matrix::{SUNMatDestroy, SUNMatrix};
use crate::sundials::sundials_nvector::{N_VDestroy, N_Vector};
use crate::sundials::sundials_types::{SUN_COMM_NULL, SUNContext, sunindextype, sunrealtype};
use crate::sundials::sunlinsol_dense::SUNLinSol_Dense;
use crate::sundials::sunmatrix_dense::SUNDenseMatrix;
use crate::{fmi3::FMU3, sim::fmi3::input::StaticInput};

/// Sized wrapper for Model
struct UserData {
    model: Arc<dyn Model>,
}

pub struct Ida {
    sunctx: SUNContext,
    yy: N_Vector,
    yp: N_Vector,
    rtol: sunrealtype,
    avtol: N_Vector,
    A: SUNMatrix,
    LS: SUNLinearSolver,
    ida_mem: *mut c_void,
    user_data: Box<UserData>,
}

macro_rules! expect_no_error {
    ($flag:expr, $message:expr) => {
        if $flag != 0 {
            return Err(Error::Solver(format!("{}: error code {}", $message, $flag)));
        }
    };
}

macro_rules! expect_not_null {
    ($ptr:expr, $message:expr) => {
        if $ptr.is_null() {
            return Err(Error::Solver($message.into()));
        }
    };
}

macro_rules! expect_ok {
    ($result:expr) => {
        if $result != fmi3Status::Ok {
            return Err(Error::fmi_call_failed($result));
        }
    };
}

extern "C" fn res(
    tt: sunrealtype,
    yy: N_Vector,
    yp: N_Vector,
    rr: N_Vector,
    user_data: *mut c_void,
) -> i32 {
    if user_data.is_null() {
        return -1;
    }

    let result = (|| -> Result<(), Error> {
        unsafe {
            let user_data = &*user_data.cast::<UserData>();
            let model = user_data.model.as_ref();

            let knowns = (*yy).as_mut();
            let unknowns = (*yp).as_mut();
            let residuals = (*rr).as_mut();
            let neq = model.neq()?;

            if neq == 0 {
                *residuals.try_get_mut(0)? = *unknowns.try_get(0)?;
                return Ok(());
            }

            if model.dae_enabled() {
                model.residuals(tt, knowns, unknowns, residuals)?;
            } else {
                model.rhs(tt, knowns, residuals)?;
                for (residual, unknown) in residuals.iter_mut().zip(unknowns) {
                    *residual -= *unknown;
                }
            }

            Ok(())
        }
    })();

    result.as_sundials_status()
}

extern "C" fn g(
    t: sunrealtype,
    yy: N_Vector,
    _yp: N_Vector,
    gout: *mut sunrealtype,
    user_data: *mut c_void,
) -> i32 {
    if user_data.is_null() {
        return -1;
    }

    let result = (|| -> Result<(), Error> {
        unsafe {
            let user_data = &*user_data.cast::<UserData>();
            let model = user_data.model.as_ref();
            let knowns = (*yy).as_mut();
            let nz = model.nz()?;
            let gout_slice = from_raw_parts_mut(gout, nz);
            let knowns = knowns.try_get_mut(0..model.neq()?)?;
            model.root(t, knowns, gout_slice)
        }
    })();

    result.as_sundials_status()
}

extern "C" fn jac(
    tt: sunrealtype,
    cj: sunrealtype,
    yy: N_Vector,
    _yp: N_Vector,
    _resvec: N_Vector,
    JJ: SUNMatrix,
    user_data: *mut c_void,
    _tmp1: N_Vector,
    _tmp2: N_Vector,
    _tmp3: N_Vector,
) -> i32 {
    if user_data.is_null() {
        return -1;
    }

    let result = (|| -> Result<(), Error> {
        unsafe {
            let user_data = &*user_data.cast::<UserData>();
            let model = user_data.model.as_ref();
            let y = (*yy).as_mut();
            let J = (*JJ).as_mut();
            let neq = model.neq()?;

            if neq == 0 {
                *J.try_get_mut(0)? = cj;
                return Ok(());
            }

            let y = y.try_get_mut(0..neq)?;
            let J = J.try_get_mut(0..neq.saturating_mul(neq))?;
            model.jacobian(tt, y, J)?;

            let nx = model.nx()?;

            for i in 0..nx {
                let index = i.saturating_mul(neq).saturating_add(i);
                let element = J.try_get_mut(index)?;
                *element -= cj;
            }

            Ok(())
        }
    })();

    result.as_sundials_status()
}

impl Solver for Ida {
    fn step(&mut self, next_time: f64) -> Result<(f64, bool), Error> {
        unsafe {
            let mut tret = 0.0;

            let retval = IDASolve(
                self.ida_mem,
                next_time,
                &mut tret,
                self.yy,
                self.yp,
                IDA_NORMAL,
            );

            if retval == IDA_TSTOP_RETURN {
                return Err(Error::Solver("IDA_TSTOP_RETURN".to_owned()));
            }

            if retval < IDA_SUCCESS {
                return Err(Error::Solver(format!("IDASolve failed with code {retval}")));
            }

            let model = self.user_data.model.as_ref();
            let neq = model.neq()?;
            let knowns = (*self.yy).as_mut().try_get(0..neq)?;

            model.apply_state(tret, knowns)?;

            Ok((tret, retval == IDA_ROOT_RETURN))
        }
    }

    fn reset(&mut self, time: f64) -> Result<(), Error> {
        unsafe {
            let knowns = (*self.yy).as_mut();
            let absolut_tolerances = (*self.avtol).as_mut();
            let unknowns = (*self.yp).as_mut();

            let model = self.user_data.model.as_ref();

            if model.neq()? == 0 {
                knowns.fill(0.0);
                unknowns.fill(0.0);
                absolut_tolerances.fill(1.0);
            } else {
                model.init(knowns, absolut_tolerances, Some(unknowns))?;

                for absolut_tolerance in absolut_tolerances.iter_mut() {
                    *absolut_tolerance *= self.rtol;
                }
            }

            expect_no_error!(IDAReInit(self.ida_mem, time, self.yy, self.yp), "");

            expect_no_error!(
                IDASVtolerances(self.ida_mem, self.rtol, self.avtol),
                "Failed to set tolerances"
            );
        }

        Ok(())
    }
}

impl Drop for Ida {
    fn drop(&mut self) {
        unsafe {
            IDAFree(&mut self.ida_mem);
            SUNLinSolFree(self.LS);
            N_VDestroy(self.yy);
            N_VDestroy(self.yp);
            N_VDestroy(self.avtol);
            SUNMatDestroy(self.A);
            SUNContext_Free(&mut self.sunctx);
        }
    }
}

pub struct IdaSolverFactory;

impl SolverFactory for IdaSolverFactory {
    fn create(
        &self,
        start_time: f64,
        rtol: f64,
        model: Arc<dyn Model>,
    ) -> Result<Box<dyn Solver>, Error> {
        if model.supports_dae() {
            model.enable_dae(true)?;
        }

        let mut user_data = Box::new(UserData { model });
        let user_data_ptr: *mut c_void = (&mut *user_data as *mut UserData).cast::<c_void>();
        let model = user_data.model.as_ref();

        let neq = model.neq()?;
        let ny = neq.max(1) as sunindextype; // add dummy variable

        unsafe {
            let mut sunctx = std::ptr::null_mut();

            expect_no_error!(
                SUNContext_Create(SUN_COMM_NULL, &mut sunctx),
                "Failed to create SUNDIALS context"
            );

            let ida_mem = IDACreate(sunctx);
            expect_not_null!(ida_mem, "Failed to create IDA memory");

            // Allocate N-vectors
            let yy: *mut crate::sundials::sundials_nvector::_generic_N_Vector =
                N_VNew_Serial(ny, sunctx);
            expect_not_null!(yy, "Failed to create yy vector");

            let yp = N_VNew_Serial(ny, sunctx);
            expect_not_null!(yp, "Failed to create yp vector");

            let avtol = N_VNew_Serial(ny, sunctx);
            expect_not_null!(avtol, "Failed to create avtol vector");

            let A = SUNDenseMatrix(ny, ny, sunctx);
            expect_not_null!(A, "Failed to create A matrix");

            // Initialize vectors
            let nominals = (*avtol).as_mut();
            let unknowns = (*yp).as_mut();

            if neq == 0 {
                (*yy).as_mut().fill(0.0);
                unknowns.fill(0.0);
                nominals.fill(1.0);
            } else {
                model.init((*yy).as_mut(), nominals, Some(unknowns))?;
                for nominal in nominals.iter_mut() {
                    *nominal *= rtol;
                }
            }

            expect_no_error!(
                IDAInit(ida_mem, res, start_time, yy, yp),
                "Failed to initilalize IDA"
            );

            if model.nz()? > 0 {
                expect_no_error!(
                    IDARootInit(ida_mem, model.nz()? as i32, g),
                    "Failed to set root function"
                );
            }

            expect_no_error!(
                IDASVtolerances(ida_mem, rtol, avtol),
                "Failed to set tolerances"
            );

            let LS = SUNLinSol_Dense(yy, A, sunctx);
            expect_not_null!(LS, "Failed to create dense SUNLinearSolver");

            expect_no_error!(
                IDASetLinearSolver(ida_mem, LS, A),
                "Failed to attach the matrix and linear solver"
            );

            if model.supports_jacobian() {
                expect_no_error!(IDASetJacFn(ida_mem, jac), "Failed to set Jacobian routine");
            }

            expect_no_error!(
                IDASetUserData(ida_mem, user_data_ptr),
                "Failed to set user data"
            );

            let ida = Ida {
                sunctx,
                yy,
                yp,
                rtol,
                avtol,
                A,
                LS,
                ida_mem,
                user_data,
            };

            Ok(Box::new(ida))
        }
    }
}
