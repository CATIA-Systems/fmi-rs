use std::sync::Arc;

use crate::fmi3::Implementation;
use crate::fmi3::log::DefaultLogger;
use crate::fmi3::native::{NativeLibrary, PLATFORM_TUPLE};
use crate::platform_binary_path;
use crate::sim::fmi3::model::create_model;
use crate::sim::fmi3::{SimulationSettings, call, set_start_values};
use crate::sim::solver::{Model, SolverFactory};
use crate::sim::{
    Error, SimulationSliceExt, next_communication_point, next_regular_point,
};
use crate::{
    fmi3::FMU3,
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

    #[allow(clippy::arc_with_non_send_sync)]
    let model = Arc::new(create_model(settings, input.clone(), fmu.clone())?);

    let mut solver = solver_factory.create(time, settings.tolerance, model.clone())?;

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
            let continuous_states = knowns.try_get(0..model.nx()?)?;
            call(fmu.setContinuousStates(continuous_states))?;

            if model.dae_enabled() {
                let algebraic_variable_vrs = model.algebraic_variable_vrs();
                if !algebraic_variable_vrs.is_empty() {
                    let algebraic_variables = knowns.try_get(model.nx()?..)?;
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
