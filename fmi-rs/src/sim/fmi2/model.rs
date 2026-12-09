use std::sync::Arc;

use crate::{
    fmi2::{
        FMU2, ME,
        types::{fmi2Status, fmi2ValueReference},
    },
    sim::{
        Error, SimulationSliceExt,
        fmi2::{SimulationSettings, input::StaticInput},
        solver::Model,
        validate_length,
    },
};

pub fn create_model(
    settings: &SimulationSettings,
    input: Option<Arc<StaticInput>>,
    fmu: Arc<FMU2<ME>>,
) -> Result<Model2, Error> {
    let mut known_vrs = vec![];
    let mut unknown_vrs = vec![];

    let supports_jacobian: bool = settings
        .model_description
        .modelExchange
        .as_ref()
        .ok_or(Error::InterfaceType)?
        .providesDirectionalDerivative;

    for unknown in &settings.model_description.derivatives {
        let unknown_variable = settings
            .model_description
            .variable_by_index(unknown.index)?;
        unknown_vrs.push(unknown_variable.valueReference);
        let known_index = unknown_variable.variableType.derivative()?;
        let known_variable = settings.model_description.variable_by_index(known_index)?;
        known_vrs.push(known_variable.valueReference);
    }

    let ode = Model2 {
        fmu,
        input,
        nx: settings.model_description.derivatives.len(),
        nz: settings.model_description.numberOfEventIndicators as usize,
        supports_jacobian,
        known_vrs,
        unknown_vrs,
    };

    Ok(ode)
}

pub struct Model2 {
    fmu: Arc<FMU2<ME>>,
    input: Option<Arc<StaticInput>>,
    nx: usize,
    nz: usize,
    supports_jacobian: bool,
    known_vrs: Vec<fmi2ValueReference>,
    unknown_vrs: Vec<fmi2ValueReference>,
}

macro_rules! expect_ok {
    ($result:expr) => {
        if $result != fmi2Status::Ok {
            return Err(Error::fmi_call_failed($result));
        }
    };
}

impl Model for Model2 {
    fn nx(&self) -> Result<usize, Error> {
        Ok(self.nx)
    }

    fn na(&self) -> Result<usize, Error> {
        Err(Error::Solver("FMI 2.0 does not support DAE".to_owned()))
    }

    fn neq(&self) -> Result<usize, Error> {
        self.nx()
    }

    fn nz(&self) -> Result<usize, Error> {
        Ok(self.nz)
    }

    fn init(
        &self,
        knowns: &mut [f64],
        nominals: &mut [f64],
        unknowns: Option<&mut [f64]>,
    ) -> Result<(), Error> {
        validate_length("x", knowns.len(), self.nx)?;
        validate_length("nominals", nominals.len(), self.nx)?;

        if self.nx > 0 {
            expect_ok!(self.fmu.getContinuousStates(knowns));
            expect_ok!(self.fmu.getNominalsOfContinuousStates(nominals));
            if let Some(unknowns) = unknowns {
                validate_length("unknowns", unknowns.len(), self.nx)?;
                expect_ok!(self.fmu.getDerivatives(unknowns));
            }
        }

        Ok(())
    }

    fn apply_state(
        &self,
        time: f64,
        knowns: &[f64],
    ) -> Result<(), Error> {
        validate_length("knowns", knowns.len(), self.nx)?;

        expect_ok!(self.fmu.setTime(time));

        if self.nx > 0 {
            expect_ok!(self.fmu.setContinuousStates(knowns));
        }
        
        if let Some(input) = &self.input {
            input.set_continuous_inputs(time, false, &self.fmu)?;
        }

        Ok(())
    }

    fn rhs(&self, time: f64, x: &[f64], der_x: &mut [f64]) -> Result<(), Error> {
        validate_length("x", x.len(), self.nx)?;
        validate_length("der_x", der_x.len(), self.nx)?;

        if self.nx > 0 {
            expect_ok!(self.fmu.setTime(time));

            if let Some(input) = &self.input {
                input.set_continuous_inputs(time, true, &self.fmu)?;
            }

            expect_ok!(self.fmu.setContinuousStates(x));
            expect_ok!(self.fmu.getDerivatives(der_x));
        }
        Ok(())
    }

    fn root(&self, time: f64, x: &[f64], z: &mut [f64]) -> Result<(), Error> {
        validate_length("x", x.len(), self.nx)?;
        validate_length("z", z.len(), self.nz)?;

        if self.nz > 0 {
            expect_ok!(self.fmu.setTime(time));
            if self.nx > 0 {
                expect_ok!(self.fmu.setContinuousStates(x));
            }
            expect_ok!(self.fmu.getEventIndicators(z));
        }
        Ok(())
    }

    fn supports_jacobian(&self) -> bool {
        self.supports_jacobian
    }

    fn jacobian(&self, time: f64, x: &[f64], J: &mut [f64]) -> Result<(), Error> {
        validate_length("x", x.len(), self.nx)?;
        let expected_jacobian_len = self
            .nx
            .checked_mul(self.nx)
            .ok_or_else(|| Error::Parameter("Jacobian size overflows usize".to_owned()))?;
        validate_length("J", J.len(), expected_jacobian_len)?;

        expect_ok!(self.fmu.setTime(time));

        if let Some(input) = &self.input {
            input.set_continuous_inputs(time, true, &self.fmu)?;
        }

        expect_ok!(self.fmu.setContinuousStates(x));

        let seed = &[1.0];

        for i in 0..self.nx {
            let start = i.saturating_mul(self.nx);
            let end = i.saturating_add(1).saturating_mul(self.nx);
            let column = J.try_get_mut(start..end)?;
            let known_vrs = self.known_vrs.try_get(i..=i)?;
            expect_ok!(self.fmu.getDirectionalDerivative(
                &self.unknown_vrs,
                known_vrs,
                seed,
                column
            ));
        }

        Ok(())
    }

    fn supports_dae(&self) -> bool {
        false
    }

    fn enable_dae(&self, _use_dae: bool) -> Result<(), Error> {
        Err(Error::Solver("FMI 2.0 does not support DAE".to_owned()))
    }

    fn dae_enabled(&self) -> bool {
        false
    }

    fn residuals(
        &self,
        _time: f64,
        _knowns: &[f64],
        _unknowns: &[f64],
        _residuals: &mut [f64],
    ) -> Result<(), Error> {
        Err(Error::Solver("FMI 2.0 does not support DAE".to_owned()))
    }
}
