use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::dae::DaeManifest;
use crate::fmi3::Implementation;
use crate::fmi3::log::DefaultLogger;
use crate::fmi3::native::{NativeLibrary, PLATFORM_TUPLE};
use crate::model_description::ModelDescriptionError;
use crate::platform_binary_path;
use crate::sim::fmi3::{SimulationSettings, call, set_start_values};
use crate::sim::solver::{ModelEquation, SolverFactory};
use crate::sim::{
    Error, SimulationSliceExt, next_communication_point, next_regular_point, validate_length,
};
use crate::{
    fmi3::{FMU3, types::*},
    sim::{
        fmi3::{input::StaticInput, recorder::Recorder},
        relative_eq, relative_ge, relative_le,
    },
};

pub fn simulate<S: SolverFactory>(
    settings: &SimulationSettings,
    solver_factory: &S,
    input: Option<Arc<StaticInput>>,
    recorder: Arc<Recorder>,
) -> Result<(), Error> {
    let start_time = settings.start_time;
    let stop_time = settings.stop_time;
    let set_stop_time = settings.set_stop_time;
    let relative_tolerance = settings.tolerance;

    let mut time = start_time;

    let model_exchange = settings
        .model_description
        .modelExchange
        .as_ref()
        .ok_or(Error::InterfaceType)?;

    let needs_completed_integrator_step = model_exchange.needsCompletedIntegratorStep;

    let logger = Arc::new(if let Some(log_file) = &settings.log_file {
        DefaultLogger::from_path(log_file).map_err(Error::io(&log_file))?
    } else {
        DefaultLogger::default()
    });

    let file = platform_binary_path(
        &settings.unzipdir,
        PLATFORM_TUPLE,
        &model_exchange.modelIdentifier,
    );

    let implementation: Box<dyn Implementation> = Box::new(NativeLibrary::load(file)?);

    let resource_dir = settings.unzipdir.join("resources");

    let resourcePath = if resource_dir.is_dir() {
        Some(resource_dir.as_path())
    } else {
        None
    };

    let fmu = FMU3::instantiateModelExchange(
        implementation,
        resourcePath,
        &settings.model_description.modelName,
        &settings.model_description.instantiationToken,
        settings.visible,
        settings.logging_on,
        logger,
        settings.log_fmi_calls,
    )?;

    set_start_values(
        &settings.start_values,
        settings.model_description.as_ref(),
        &fmu,
    )?;

    // let (_dae, algebraic_variable_vrs) = if settings.enable_dae {
    //     let (dae, vrs) = create_dae(settings, input.clone(), fmu.clone())?;
    //     (Some(dae), vrs)
    // } else {
    //     (None, vec![])
    // };

    call(fmu.enterInitializationMode(
        if settings.set_tolerance {
            Some(settings.tolerance)
        } else {
            None
        },
        time,
        if set_stop_time { Some(stop_time) } else { None },
    ))?;

    if let Some(input) = input.as_deref() {
        input.set_discrete_inputs(time, &fmu)?;
        input.set_continuous_inputs(time, false, &fmu)?;
    }

    call(fmu.exitInitializationMode())?;

    let mut next_event_time = None;

    // initial event iteration
    loop {
        let mut discreteStatesNeedUpdate = false;
        let mut terminateSimulation = false;
        let mut nominalsOfContinuousStatesChanged = false;
        let mut valuesOfContinuousStatesChanged = false;

        call(fmu.updateDiscreteStates(
            &mut discreteStatesNeedUpdate,
            &mut terminateSimulation,
            &mut nominalsOfContinuousStatesChanged,
            &mut valuesOfContinuousStatesChanged,
            &mut next_event_time,
        ))?;

        if terminateSimulation {
            call(fmu.terminate())?;
            return Ok(());
        }

        if !discreteStatesNeedUpdate {
            break;
        }
    }

    call(fmu.enterContinuousTimeMode())?;

    let ode = Arc::new(create_ode(settings, input.clone(), fmu.clone())?);

    let mut solver = solver_factory.create(time, settings.tolerance, ode.clone())?;

    let mut n_steps = 0;

    loop {
        recorder.sample(time, &fmu)?;

        if relative_ge(time, stop_time, relative_tolerance) {
            break;
        }

        let next_regular_point = next_regular_point(
            settings.log_time_scale,
            start_time,
            settings.output_interval,
            n_steps,
        )?;

        let next_input_event_time = input.as_ref().and_then(|i| i.next_event_time(time));

        let next_communication_point = next_communication_point(
            next_regular_point,
            next_input_event_time,
            next_event_time,
            stop_time,
            relative_tolerance,
        );

        let (knowns, is_state_event);
        (time, knowns, is_state_event) = solver.step(next_communication_point)?;

        let is_input_event =
            next_input_event_time.is_some_and(|t| relative_eq(t, time, relative_tolerance));

        let is_time_event =
            next_event_time.is_some_and(|t| relative_eq(t, time, relative_tolerance));

        call(fmu.setTime(time))?;

        if !knowns.is_empty() { 
            let continuous_states = knowns.try_get(0..ode.nx())?;
            call(fmu.setContinuousStates(continuous_states))?;
            
            if ode.dae_enabled() {
                let algebraic_variable_vrs = ode.algebraic_variable_vrs();
                if !algebraic_variable_vrs.is_empty() {
                    let algebraic_variables = knowns.try_get(ode.nx()..)?;
                    call(fmu.setFloat64(algebraic_variable_vrs, algebraic_variables))?;
                }
            }
        }

        if let Some(input) = &input {
            input.set_continuous_inputs(time, false, &fmu)?;
        }

        if relative_eq(time, next_regular_point, relative_tolerance) {
            n_steps = n_steps.saturating_add(1);
        }

        let mut is_step_event = false;

        if needs_completed_integrator_step {
            let mut terminate_simulation = false;

            call(fmu.completedIntegratorStep(
                false,
                &mut is_step_event,
                &mut terminate_simulation,
            ))?;

            if terminate_simulation {
                call(fmu.terminate())?;
                return Ok(());
            }
        }

        if is_input_event || is_time_event || is_state_event || is_step_event {
            recorder.sample(time, &fmu)?;

            call(fmu.enterEventMode())?;

            if is_input_event && let Some(input) = &input {
                input.set_discrete_inputs(time, &fmu)?;
                input.set_continuous_inputs(time, true, &fmu)?;
            }

            loop {
                let mut discreteStatesNeedUpdate = false;
                let mut terminateSimulation = false;
                let mut nominalsOfContinuousStatesChanged = false;
                let mut valuesOfContinuousStatesChanged = false;

                call(fmu.updateDiscreteStates(
                    &mut discreteStatesNeedUpdate,
                    &mut terminateSimulation,
                    &mut nominalsOfContinuousStatesChanged,
                    &mut valuesOfContinuousStatesChanged,
                    &mut next_event_time,
                ))?;

                if let Some(next_event_time) = next_event_time
                    && relative_le(next_event_time, time, relative_tolerance)
                {
                    return Err(Error::NextEventTime {
                        time,
                        next_event_time,
                        relative_tolerance,
                    });
                }

                if terminateSimulation {
                    call(fmu.terminate())?;
                    return Ok(());
                }

                if !discreteStatesNeedUpdate {
                    break;
                }
            }

            call(fmu.enterContinuousTimeMode())?;

            solver.reset(time)?;
        }
    }

    call(fmu.terminate())?;

    Ok(())
}

struct OdeConfig {
    nx: usize,
    nz: usize,
    known_vrs: Vec<fmi3ValueReference>,
    unknown_vrs: Vec<fmi3ValueReference>,
}

pub struct ModelEquations3 {
    fmu: Arc<FMU3>,
    input: Option<Arc<StaticInput>>,
    supports_jacobian: bool,
    ode: OdeConfig,
    dae_enabled: AtomicBool,
    dae: Option<DaeConfig>,
}

impl ModelEquations3 {
    pub fn known_vrs(&self) -> &[fmi3ValueReference] {
        if self.dae_enabled.load(Ordering::Acquire) && let Some(dae) = &self.dae {
            &dae.known_vrs
        } else {
            &self.ode.known_vrs
        }
    }

    pub fn unknown_vrs(&self) -> &[fmi3ValueReference] {
        if self.dae_enabled.load(Ordering::Acquire) && let Some(dae) = &self.dae {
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
        if self.dae_enabled.load(Ordering::Acquire) && let Some(dae) = &self.dae {
            &dae.known_vrs
                .try_get(dae.nx..)
                .unwrap_or_default()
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

impl ModelEquation for ModelEquations3 {
    fn nx(&self) -> usize {
        if self.dae_enabled.load(Ordering::Acquire) {
            self.dae
                .as_ref()
                .map_or(0, |dae| dae.nx) 
        } else {
            self.ode.nx
        }
    }

    fn na(&self) -> Result<usize, Error> {
        Ok(self.dae_config()?.algebraic_variable_nominals.len())
        // self.dae
        //     .as_ref()
        //     .map_or(0, |dae| dae.algebraic_variable_nominals.len())
    }
    
    fn neq(&self) -> usize {
        self.nx().saturating_add(self.na().unwrap())
    }

    fn nz(&self) -> usize {
        if self.dae_enabled.load(Ordering::Acquire) {
            self.dae
                .as_ref()
                .map_or(0, |dae| dae.nz)
        } else {
            self.ode.nz
        }
    }

    fn init(&self, knowns: &mut [f64], nominals: &mut [f64], unknowns: Option<&mut [f64]>) -> Result<(), Error> {
        let dae = self.dae_config()?;
        let nx = self.nx();
        let neq = nx.saturating_add(self.na()?);
        
        validate_length("knowns", knowns.len(), neq)?;
        validate_length("nominals", nominals.len(), neq)?;
        
        expect_ok!(self.fmu.getFloat64(&dae.known_vrs, knowns));
        
        if let Some(unknowns) = unknowns {
            validate_length("unknowns", unknowns.len(), neq)?;
            expect_ok!(self.fmu.getFloat64(&dae.unknown_vrs, unknowns));
        }

        let continuous_state_nominals = nominals.try_get_mut(0..nx)?;

        expect_ok!(
            self.fmu
                .getNominalsOfContinuousStates(continuous_state_nominals)
        );

        for (i, v) in dae.algebraic_variable_nominals.iter().enumerate() {
            nominals.set(dae.nx.saturating_add(i), *v)?;
        }

        // if self.nx > 0 {
        //     expect_ok!(self.fmu.getContinuousStates(x));
        //     expect_ok!(self.fmu.getNominalsOfContinuousStates(nominals));
        // }
        
        Ok(())
    }

    fn f(&self, time: f64, x: &[f64], der_x: &mut [f64]) -> Result<(), Error> {
        if self.is_dae() {
            return Err(Error::Solver("f() may only be called in ODE mode".to_owned()));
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

    fn g(&self, time: f64, knowns: &[f64], z: &mut [f64]) -> Result<(), Error> {
        validate_length("knowns", knowns.len(), self.neq())?;
        validate_length("z", z.len(), self.nz())?;

        if self.nz() > 0 {
            expect_ok!(self.fmu.setTime(time));
            if self.neq() > 0 {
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
        let neq = self.neq();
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
        // expect_ok!(self.fmu.setContinuousStates(x));

        for i in 0..neq {
            let mut seed = vec![0.0; neq];
            seed.set(i, 1.0)?;
            let column = J.try_get_mut(
                i.saturating_mul(neq)..i.saturating_add(1).saturating_mul(neq)
            )?;
            expect_ok!(self.fmu.getDirectionalDerivative(
                &self.unknown_vrs(),
                &self.known_vrs(),
                &seed,
                column
            ));
        }

        Ok(())
    }

    fn supports_dae(&self) -> bool {
        self.dae.is_some()
    }

    // fn into_dae(self: Arc<Self>) -> Result<Arc<dyn Dae>, Error> {
    //     let dae = self.dae_config()?;
    //     let fmu: &_ = &self.fmu;
    //     call(fmu.enterEventMode())?;
    //     call(fmu.enterConfigurationMode())?;
    //     call(fmu.setBoolean(&[dae.enable_dae_vr], &[true]))?;
    //     call(fmu.exitConfigurationMode())?;
    //     call(fmu.enterContinuousTimeMode())?;
    //     self.is_dae.store(true, Ordering::Release);
    //     Ok(self)
    // }
    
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

fn create_ode(
    settings: &SimulationSettings,
    input: Option<Arc<StaticInput>>,
    fmu: Arc<FMU3>,
) -> Result<ModelEquations3, Error> {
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

    let dae = settings.enable_dae.then_some(create_dae(settings)?);

    let ode = ModelEquations3 {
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

// impl Dae for Ode3 {
//     fn neq(&self) -> usize {
//         self.dae.as_ref().map_or(0, |d| d.known_vrs.len())
//     }

//     fn nx(&self) -> usize {
//         self.dae.as_ref().map_or(0, |d| d.nx)
//     }

//     fn nz(&self) -> usize {
//         self.dae.as_ref().map_or(0, |d| d.nz)
//     }

//     fn init(
//         &self,
//         knowns: &mut [f64],
//         nominals: &mut [f64],
//         unknowns: &mut [f64],
//     ) -> Result<(), Error> {
//         let dae = self.dae_config()?;

//         expect_ok!(self.fmu.getFloat64(&dae.known_vrs, knowns));
//         expect_ok!(self.fmu.getFloat64(&dae.unknown_vrs, unknowns));

//         let continuous_state_nominals = nominals.try_get_mut(0..dae.nx)?;

//         expect_ok!(
//             self.fmu
//                 .getNominalsOfContinuousStates(continuous_state_nominals)
//         );

//         for (i, v) in dae.algebraic_variable_nominals.iter().enumerate() {
//             nominals.set(dae.nx.saturating_add(i), *v)?;
//         }

//         Ok(())
//     }

//     fn residuals(
//         &self,
//         time: f64,
//         knowns: &[f64],
//         unknowns: &[f64],
//         residuals: &mut [f64],
//     ) -> Result<(), Error> {
//         let dae = self.dae_config()?;

//         expect_ok!(self.fmu.setTime(time));

//         if let Some(input) = &self.input {
//             input.set_continuous_inputs(time, true, &self.fmu)?;
//         }

//         expect_ok!(self.fmu.setFloat64(&dae.known_vrs, knowns));

//         expect_ok!(self.fmu.getFloat64(&dae.unknown_vrs, residuals));

//         for (residual, unknown) in residuals.iter_mut().zip(unknowns).take(dae.nx) {
//             *residual -= *unknown;
//         }

//         Ok(())
//     }

//     fn root(&self, time: f64, knowns: &[f64], z: &mut [f64]) -> Result<(), Error> {
//         let dae = self.dae_config()?;

//         expect_ok!(self.fmu.setTime(time));

//         if let Some(input) = &self.input {
//             input.set_continuous_inputs(time, true, &self.fmu)?;
//         }

//         expect_ok!(self.fmu.setFloat64(&dae.known_vrs, knowns));
//         expect_ok!(self.fmu.getEventIndicators(z));

//         Ok(())
//     }

//     fn jacobian(&self, time: f64, knowns: &[f64], alpha: f64, J: &mut [f64]) -> Result<(), Error> {
//         let dae = self.dae_config()?;

//         expect_ok!(self.fmu.setTime(time));

//         if let Some(input) = &self.input {
//             input.set_continuous_inputs(time, true, &self.fmu)?;
//         }

//         expect_ok!(self.fmu.setFloat64(&dae.known_vrs, knowns));

//         let n = dae.known_vrs.len();

//         for i in 0..n {
//             let mut seed = vec![0.0; n];
//             seed.set(i, 1.0)?;

//             let column =
//                 J.try_get_mut(i.saturating_mul(n)..i.saturating_add(1).saturating_mul(n))?;

//             expect_ok!(self.fmu.getDirectionalDerivative(
//                 &dae.unknown_vrs,
//                 &dae.known_vrs,
//                 &seed,
//                 column
//             ));

//             if i < dae.nx {
//                 let slot = column.try_get_mut(i)?;
//                 *slot -= alpha;
//             }
//         }

//         Ok(())
//     }
// }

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

    let enable_dae_vr = dae_manifest.enableDaeParameter.valueReference;

    Ok(DaeConfig {
        nx: 2,
        nz: 2,
        enable_dae_vr,
        known_vrs,
        unknown_vrs,
        algebraic_variable_nominals,
    })
}
