use std::sync::Arc;

use crate::{Error, sim::relative_eq};

/// Presents the model as a hybrid ODE or optionally DAE to the solver.
pub trait Model {
    /// Number of continuous states
    fn nx(&self) -> Result<usize, Error>;

    /// Number of algebraic variables
    fn na(&self) -> Result<usize, Error>;

    /// Number of equations
    fn neq(&self) -> Result<usize, Error>;

    /// Number of event indicators
    fn nz(&self) -> Result<usize, Error>;

    /// Initializes the knowns, nominal values, and optionally unknowns.
    fn init(
        &self,
        knowns: &mut [f64],
        nominals: &mut [f64],
        unknowns: Option<&mut [f64]>,
    ) -> Result<(), Error>;

    /// Applies an accepted solver state, time, and inputs to the model.
    fn apply_state(&self, time: f64, knowns: &[f64]) -> Result<(), Error>;

    /// Evaluates the time derivatives of the continuous states.
    fn rhs(&self, time: f64, x: &[f64], der_x: &mut [f64]) -> Result<(), Error>;

    /// Evaluates event indicators for the current time and continuous states.
    fn root(&self, time: f64, x: &[f64], z: &mut [f64]) -> Result<(), Error>;

    /// Evaluates the algebraic residual equations.
    fn residuals(
        &self,
        time: f64,
        knowns: &[f64],
        unknowns: &[f64],
        residuals: &mut [f64],
    ) -> Result<(), Error>;

    /// Returns whether the model provides a Jacobian.
    fn supports_jacobian(&self) -> bool;

    /// Evaluates the Jacobian at the given time and continuous states.
    fn jacobian(&self, time: f64, x: &[f64], J: &mut [f64]) -> Result<(), Error>;

    /// Returns whether the model supports DAE mode.
    fn supports_dae(&self) -> bool;

    /// Enables or disables DAE mode for the model.
    fn enable_dae(&self, enable: bool) -> Result<(), Error>;

    /// Returns whether DAE mode is currently enabled.
    fn dae_enabled(&self) -> bool;
}

pub trait Solver {
    fn min_step_size(&self) -> Option<f64> {
        None
    }
    fn reset(&mut self, time: f64) -> Result<(), Error>;
    fn step(&mut self, next_time: f64) -> Result<(f64, bool), Error>;
}

pub trait SolverFactory {
    fn create(
        &self,
        start_time: f64,
        relative_tolerance: f64,
        model: Arc<dyn Model>,
    ) -> Result<Box<dyn Solver>, Error>;
}

pub struct ForwardEuler {
    start_time: f64,
    fixed_step_size: f64,
    relative_tolerance: f64,
    n_steps: usize,
    x: Vec<f64>,
    nominals: Vec<f64>,
    der_x: Vec<f64>,
    z: Vec<f64>,
    pre_z: Vec<f64>,
    model: Arc<dyn Model>,
}

pub struct ForwardEulerFactory {
    pub fixed_step_size: f64,
}

impl SolverFactory for ForwardEulerFactory {
    fn create(
        &self,
        start_time: f64,
        relative_tolerance: f64,
        model: Arc<dyn Model>,
    ) -> Result<Box<dyn Solver>, Error> {
        let nx = model.nx()?;
        let nz = model.nz()?;

        let mut x: Vec<f64> = vec![0.0; nx];
        let mut nominals: Vec<f64> = vec![0.0; nx];
        let der_x = vec![0.0; nx];
        let z = vec![0.0; nz];
        let mut pre_z = vec![0.0; nz];

        model.init(x.as_mut_slice(), nominals.as_mut_slice(), None)?;
        model.root(start_time, x.as_slice(), pre_z.as_mut_slice())?;

        Ok(Box::new(ForwardEuler {
            start_time,
            fixed_step_size: self.fixed_step_size,
            relative_tolerance,
            n_steps: 0,
            x,
            nominals,
            der_x,
            z,
            pre_z,
            model,
        }))
    }
}

impl ForwardEuler {
    fn do_fixed_step(&mut self) -> Result<(f64, bool), Error> {
        let time = self.start_time + self.n_steps as f64 * self.fixed_step_size;

        self.model.rhs(time, &self.x, &mut self.der_x)?;

        for (x, der_x) in self.x.iter_mut().zip(self.der_x.iter()) {
            *x += *der_x * self.fixed_step_size;
        }

        self.n_steps = self.n_steps.saturating_add(1);

        let time = self.start_time + self.n_steps as f64 * self.fixed_step_size;

        self.model.root(time, &self.x, &mut self.z)?;

        let mut state_event = false;

        for (z, pre_z) in self.z.iter().zip(self.pre_z.iter_mut()) {
            if (*pre_z <= 0.0 && *z > 0.0) || (*pre_z > 0.0 && *z <= 0.0) {
                state_event = true;
            }
            *pre_z = *z;
        }

        Ok((time, state_event))
    }
}

impl Solver for ForwardEuler {
    fn min_step_size(&self) -> Option<f64> {
        Some(self.fixed_step_size)
    }

    fn reset(&mut self, time: f64) -> Result<(), Error> {
        self.start_time = time;
        self.n_steps = 0;
        self.model.init(&mut self.x, &mut self.nominals, None)?;
        self.model.root(time, &self.x, &mut self.pre_z)?;
        self.der_x.fill(0.0);
        self.z.fill(0.0);
        Ok(())
    }

    fn step(&mut self, next_time: f64) -> Result<(f64, bool), Error> {
        let mut time = self.start_time + self.n_steps as f64 * self.fixed_step_size;

        if next_time - time < self.fixed_step_size
            && !relative_eq(
                next_time,
                time + self.fixed_step_size,
                self.relative_tolerance,
            )
        {
            return Err(Error::Parameter(format!(
                "Next time ({next_time}) is too close to current time ({time})"
            )));
        }

        let mut is_state_event = false;

        while time + self.fixed_step_size < next_time
            || relative_eq(
                time + self.fixed_step_size,
                next_time,
                self.relative_tolerance,
            )
        {
            let (time_reached, state_event) = self.do_fixed_step()?;

            if state_event {
                time = time_reached;
                is_state_event = true;
                break;
            }

            time = time_reached;
        }

        self.model.apply_state(time, &self.x)?;

        Ok((time, is_state_event))
    }
}
