use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::dae::DaeManifest;
use crate::model_description::ModelDescriptionError;
use crate::sim::fmi3::{SimulationSettings, call};
use crate::sim::solver::Model;
use crate::sim::{Error, SimulationSliceExt, validate_length};
use crate::{
    fmi3::{FMU3, types::*},
    sim::fmi3::input::StaticInput,
};

struct OdeConfig {
    nx: usize,
    nz: usize,
    known_vrs: Vec<fmi3ValueReference>,
    unknown_vrs: Vec<fmi3ValueReference>,
}

pub struct Model3 {
    fmu: Arc<FMU3>,
    input: Option<Arc<StaticInput>>,
    supports_jacobian: bool,
    ode: OdeConfig,
    dae_enabled: AtomicBool,
    dae: Option<DaeConfig>,
}

impl Model3 {
    pub fn known_vrs(&self) -> &[fmi3ValueReference] {
        if self.dae_enabled.load(Ordering::Acquire)
            && let Some(dae) = &self.dae
        {
            &dae.known_vrs
        } else {
            &self.ode.known_vrs
        }
    }

    pub fn unknown_vrs(&self) -> &[fmi3ValueReference] {
        if self.dae_enabled.load(Ordering::Acquire)
            && let Some(dae) = &self.dae
        {
            &dae.unknown_vrs
        } else {
            &self.ode.unknown_vrs
        }
    }

    fn dae_config(&self) -> Result<&DaeConfig, Error> {
        self.dae
            .as_ref()
            .ok_or_else(|| Error::Solver("DAE is not supported".to_owned()))
    }

    fn is_dae(&self) -> bool {
        self.dae_enabled.load(Ordering::Acquire)
    }

    pub fn algebraic_variable_vrs(&self) -> &[u32] {
        if self.dae_enabled.load(Ordering::Acquire)
            && let Some(dae) = &self.dae
        {
            dae.known_vrs.try_get(dae.nx..).unwrap_or_default()
        } else {
            &[]
        }
    }
}

macro_rules! expect_ok {
    ($result:expr) => {
        if $result != fmi3Status::Ok {
            return Err(Error::fmi_call_failed($result));
        }
    };
}

impl Model for Model3 {
    fn nx(&self) -> Result<usize, Error> {
        Ok(if self.is_dae() {
            self.dae_config()?.nx
        } else {
            self.ode.nx
        })
    }

    fn na(&self) -> Result<usize, Error> {
        Ok(self.dae_config()?.algebraic_variable_nominals.len())
    }

    fn neq(&self) -> Result<usize, Error> {
        let mut neq = self.nx()?;
        if self.is_dae() {
            neq = neq.saturating_add(self.na()?);
        }
        Ok(neq)
    }

    fn nz(&self) -> Result<usize, Error> {
        Ok(if self.is_dae() {
            self.dae_config()?.nz
        } else {
            self.ode.nz
        })
    }

    fn init(
        &self,
        knowns: &mut [f64],
        nominals: &mut [f64],
        unknowns: Option<&mut [f64]>,
    ) -> Result<(), Error> {
        let nx = self.nx()?;
        let neq = self.neq()?;

        validate_length("knowns", knowns.len(), neq)?;
        validate_length("nominals", nominals.len(), neq)?;

        expect_ok!(self.fmu.getFloat64(self.known_vrs(), knowns));

        if let Some(unknowns) = unknowns {
            validate_length("unknowns", unknowns.len(), neq)?;
            expect_ok!(self.fmu.getFloat64(self.unknown_vrs(), unknowns));
        }

        let continuous_state_nominals = nominals.try_get_mut(0..nx)?;

        expect_ok!(
            self.fmu
                .getNominalsOfContinuousStates(continuous_state_nominals)
        );

        if self.is_dae() {
            let dae = self.dae_config()?;
            for (i, v) in dae.algebraic_variable_nominals.iter().enumerate() {
                nominals.set(nx.saturating_add(i), *v)?;
            }
        }

        Ok(())
    }

    fn apply_state(
        &self,
        time: f64,
        knowns: &[f64],
    ) -> Result<(), Error> {
        let nx = self.nx()?;
        validate_length("knowns", knowns.len(), self.neq()?)?;

        expect_ok!(self.fmu.setTime(time));

        if nx > 0 {
            expect_ok!(self.fmu.setContinuousStates(knowns.try_get(0..nx)?));
        }

        if self.dae_enabled() {
            let algebraic_variable_vrs = self.algebraic_variable_vrs();
            if !algebraic_variable_vrs.is_empty() {
                expect_ok!(
                    self.fmu
                        .setFloat64(algebraic_variable_vrs, knowns.try_get(nx..)?)
                );
            }
        }

        if let Some(input) = &self.input {
            input.set_continuous_inputs(time, false, &self.fmu)?;
        }

        Ok(())
    }

    fn rhs(&self, time: f64, x: &[f64], der_x: &mut [f64]) -> Result<(), Error> {
        if self.is_dae() {
            return Err(Error::Solver(
                "f() may only be called in ODE mode".to_owned(),
            ));
        }

        validate_length("x", x.len(), self.ode.nx)?;
        validate_length("der_x", der_x.len(), self.ode.nx)?;

        expect_ok!(self.fmu.setTime(time));

        if let Some(input) = &self.input {
            input.set_continuous_inputs(time, true, &self.fmu)?;
        }

        if self.ode.nx > 0 {
            expect_ok!(self.fmu.setContinuousStates(x));
            expect_ok!(self.fmu.getContinuousStateDerivatives(der_x));
        }

        Ok(())
    }

    fn root(&self, time: f64, knowns: &[f64], z: &mut [f64]) -> Result<(), Error> {
        let neq = self.neq()?;
        let nz = self.nz()?;
        validate_length("knowns", knowns.len(), neq)?;
        validate_length("z", z.len(), nz)?;

        if nz > 0 {
            expect_ok!(self.fmu.setTime(time));
            if neq > 0 {
                expect_ok!(self.fmu.setFloat64(self.known_vrs(), knowns));
            }
            expect_ok!(self.fmu.getEventIndicators(z));
        }

        Ok(())
    }

    fn supports_jacobian(&self) -> bool {
        self.supports_jacobian
    }

    fn jacobian(&self, time: f64, knowns: &[f64], J: &mut [f64]) -> Result<(), Error> {
        let neq = self.neq()?;
        validate_length("knowns", knowns.len(), neq)?;
        let expected_jacobian_len = neq
            .checked_mul(neq)
            .ok_or_else(|| Error::Parameter("Jacobian size overflows usize".to_owned()))?;
        validate_length("J", J.len(), expected_jacobian_len)?;

        expect_ok!(self.fmu.setTime(time));

        if let Some(input) = &self.input {
            input.set_continuous_inputs(time, true, &self.fmu)?;
        }

        expect_ok!(self.fmu.setFloat64(self.known_vrs(), knowns));

        for i in 0..neq {
            let mut seed = vec![0.0; neq];
            seed.set(i, 1.0)?;
            let column =
                J.try_get_mut(i.saturating_mul(neq)..i.saturating_add(1).saturating_mul(neq))?;
            expect_ok!(self.fmu.getDirectionalDerivative(
                self.unknown_vrs(),
                self.known_vrs(),
                &seed,
                column
            ));
        }

        Ok(())
    }

    fn supports_dae(&self) -> bool {
        self.dae.is_some()
    }

    fn enable_dae(&self, enable: bool) -> Result<(), Error> {
        let dae = self.dae_config()?;
        let fmu: &_ = &self.fmu;
        call(fmu.enterEventMode())?;
        call(fmu.enterConfigurationMode())?;
        call(fmu.setBoolean(&[dae.enable_dae_vr], &[enable]))?;
        call(fmu.exitConfigurationMode())?;
        call(fmu.enterContinuousTimeMode())?;
        self.dae_enabled.store(enable, Ordering::Release);
        Ok(())
    }

    fn dae_enabled(&self) -> bool {
        self.dae_enabled.load(Ordering::Acquire)
    }

    fn residuals(
        &self,
        time: f64,
        knowns: &[f64],
        unknowns: &[f64],
        residuals: &mut [f64],
    ) -> Result<(), Error> {
        let dae = self.dae_config()?;

        expect_ok!(self.fmu.setTime(time));

        if let Some(input) = &self.input {
            input.set_continuous_inputs(time, true, &self.fmu)?;
        }

        expect_ok!(self.fmu.setFloat64(&dae.known_vrs, knowns));

        expect_ok!(self.fmu.getFloat64(&dae.unknown_vrs, residuals));

        for (residual, unknown) in residuals.iter_mut().zip(unknowns).take(dae.nx) {
            *residual -= *unknown;
        }

        Ok(())
    }
}

pub fn create_model(
    settings: &SimulationSettings,
    input: Option<Arc<StaticInput>>,
    fmu: Arc<FMU3>,
) -> Result<Model3, Error> {
    let mut nx = 0;
    let mut nz = 0;

    call(fmu.getNumberOfContinuousStates(&mut nx))?;
    call(fmu.getNumberOfEventIndicators(&mut nz))?;

    let mut known_vrs = vec![];
    let mut unknown_vrs = vec![];

    let supports_jacobian: bool = settings
        .model_description
        .modelExchange
        .as_ref()
        .ok_or(Error::InterfaceType)?
        .providesDirectionalDerivatives;

    for unknown in &settings.model_description.derivatives {
        unknown_vrs.push(unknown.valueReference);
        known_vrs.push(
            settings
                .model_description
                .variable_by_value_reference(unknown.valueReference)?
                .variableType
                .derivative()
                .ok_or(ModelDescriptionError::ValueReference(
                    unknown.valueReference,
                ))?,
        );
    }

    let ode = OdeConfig {
        nx,
        nz,
        known_vrs,
        unknown_vrs,
    };

    let dae = if settings.enable_dae {
        Some(create_dae(settings)?)
    } else {
        None
    };

    let ode = Model3 {
        fmu,
        input,
        supports_jacobian,
        ode,
        dae_enabled: AtomicBool::new(false),
        dae,
    };

    Ok(ode)
}

struct DaeConfig {
    nx: usize,
    nz: usize,
    enable_dae_vr: fmi3ValueReference,
    known_vrs: Vec<fmi3ValueReference>,
    unknown_vrs: Vec<fmi3ValueReference>,
    algebraic_variable_nominals: Vec<fmi3Float64>,
}

fn create_dae(settings: &SimulationSettings) -> Result<DaeConfig, Error> {
    let dae_manifest_path = settings
        .unzipdir
        .join("extra")
        .join("org.fmi-standard.fmi-ls-dae")
        .join("fmi-ls-manifest.xml");
    let dae_manifest = DaeManifest::from_file(dae_manifest_path)?;

    let mut continuous_state_vrs = vec![];
    let mut continuous_state_derivative_vrs = vec![];
    let mut algebraic_variable_vrs = vec![];
    let mut algebraic_variable_nominals = vec![];

    for derivative in dae_manifest.modelStructure.continuousStateDerivatives {
        continuous_state_derivative_vrs.push(derivative.valueReference);

        let derivative_variable = settings
            .model_description
            .variable_by_value_reference(derivative.valueReference)?;

        let continuous_state_vr =
            derivative_variable
                .variableType
                .derivative()
                .ok_or_else(|| {
                    Error::Parameter(format!(
                        "Variable '{}' is missing the derivative attribute",
                        derivative_variable.name
                    ))
                })?;

        continuous_state_vrs.push(continuous_state_vr);
    }

    for algebraic_variable in &dae_manifest.algebraicVariables.algebraicVariables {
        algebraic_variable_vrs.push(algebraic_variable.valueReference);
        let variable = settings
            .model_description
            .variable_by_value_reference(algebraic_variable.valueReference)?;
        algebraic_variable_nominals.push(variable.variableType.nominal_as_f64().unwrap_or(1.0));
    }

    let residual_vrs: Vec<u32> = dae_manifest
        .modelStructure
        .residuals
        .iter()
        .map(|r| r.valueReference)
        .collect();

    let known_vrs: Vec<u32> = continuous_state_vrs
        .clone()
        .into_iter()
        .chain(algebraic_variable_vrs.clone())
        .collect();

    let unknown_vrs: Vec<u32> = continuous_state_derivative_vrs
        .clone()
        .into_iter()
        .chain(residual_vrs)
        .collect();

    let nx = continuous_state_vrs.len();
    let nz = dae_manifest.modelStructure.eventIndicators.len();
    let enable_dae_vr = dae_manifest.enableDaeParameter.valueReference;

    Ok(DaeConfig {
        nx,
        nz,
        enable_dae_vr,
        known_vrs,
        unknown_vrs,
        algebraic_variable_nominals,
    })
}
