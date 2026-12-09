use std::sync::Arc;

use crate::{
    fmi2::{
        FMU2, ME,
        log::DefaultLogger,
        types::{fmi2False, fmi2Real},
    },
    sim::{
        Error,
        fmi2::{
            SimulationSettings, call, input::StaticInput, model::create_model,
            read_initial_fmu_state, recorder::Recorder, set_start_values, write_final_fmu_state,
        },
        next_communication_point, next_regular_point, relative_eq, relative_ge, relative_le,
        solver::SolverFactory,
        validate_simulation_steps,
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
    let output_interval = settings.output_interval;
    let relative_tolerance = settings.tolerance;

    validate_simulation_steps(start_time, stop_time, output_interval, relative_tolerance)
        .map_err(|e| Error::Parameter(e.to_string()))?;

    let mut time = start_time;

    let model_exchange = settings
        .model_description
        .modelExchange
        .as_ref()
        .ok_or(Error::InterfaceType)?;

    let needs_completed_integrator_step = !model_exchange.completedIntegratorStepNotNeeded;

    let logger = Arc::new(if let Some(log_file) = &settings.log_file {
        DefaultLogger::from_path(log_file).map_err(Error::io(&log_file))?
    } else {
        DefaultLogger::default()
    });

    let fmu = FMU2::<ME>::new(
        &settings.unzipdir,
        &model_exchange.modelIdentifier,
        &settings.model_description.modelName,
        &settings.model_description.guid,
        false,
        settings.logging_on,
        settings.log_fmi_calls,
        logger,
        !model_exchange.canNotUseMemoryManagementFunctions,
    )?;

    let mut next_event_time: Option<fmi2Real> = None;

    if let Some(path) = &settings.initial_fmu_state_file {
        read_initial_fmu_state(&fmu, path)?;
        set_start_values(&settings.start_values, &settings.model_description, &fmu)?;
    } else {
        set_start_values(&settings.start_values, &settings.model_description, &fmu)?;

        call(fmu.setupExperiment(
            if settings.set_tolerance {
                Some(settings.tolerance)
            } else {
                None
            },
            time,
            if set_stop_time { Some(stop_time) } else { None },
        ))?;

        call(fmu.enterInitializationMode())?;

        if let Some(input) = &input {
            input.set_discrete_inputs(time, &fmu)?;
            input.set_continuous_inputs(time, true, &fmu)?;
        }

        call(fmu.exitInitializationMode())?;

        loop {
            let mut newDiscreteStatesNeeded: bool = false;
            let mut terminateSimulation: bool = false;
            let mut _nominalsOfContinuousStatesChanged: bool = false;
            let mut _valuesOfContinuousStatesChanged: bool = false;

            call(fmu.newDiscreteStates(
                &mut newDiscreteStatesNeeded,
                &mut terminateSimulation,
                &mut _nominalsOfContinuousStatesChanged,
                &mut _valuesOfContinuousStatesChanged,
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

            if !newDiscreteStatesNeeded {
                break;
            }
        }

        call(fmu.enterContinuousTimeMode())?;
    }

    let model = create_model(settings, input.clone(), fmu.clone())?;

    #[allow(clippy::arc_with_non_send_sync)]
    let mut solver = solver_factory.create(time, settings.tolerance, Arc::new(model))?;

    let mut n_steps = 0;

    loop {
        recorder.sample(time, &fmu)?;

        if relative_ge(time, stop_time, relative_tolerance) {
            break;
        }

        let next_regular_point = next_regular_point(
            settings.log_time_scale,
            start_time,
            output_interval,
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

        let (x, is_state_event);
        (time, x, is_state_event) = solver.step(next_communication_point)?;

        let is_input_event =
            next_input_event_time.is_some_and(|t| relative_eq(t, time, relative_tolerance));

        let is_time_event =
            next_event_time.is_some_and(|t| relative_eq(t, time, relative_tolerance));

        call(fmu.setTime(time))?;

        if !x.is_empty() {
            call(fmu.setContinuousStates(x))?;
        }

        if let Some(input) = &input {
            input.set_continuous_inputs(time, false, &fmu)?;
        }

        if relative_eq(time, next_regular_point, relative_tolerance) {
            n_steps = n_steps.saturating_add(1);
        }

        let is_step_event = if needs_completed_integrator_step {
            let mut is_step_event = fmi2False;
            let mut terminate_simulation = fmi2False;

            call(fmu.completedIntegratorStep(
                fmi2False,
                &mut is_step_event,
                &mut terminate_simulation,
            ))?;

            if terminate_simulation != fmi2False {
                call(fmu.terminate())?;
                return Ok(());
            }

            is_step_event != fmi2False
        } else {
            false
        };

        if is_input_event || is_time_event || is_state_event || is_step_event {
            recorder.sample(time, &fmu)?;

            call(fmu.enterEventMode())?;

            if is_input_event && let Some(input) = &input {
                input.set_discrete_inputs(time, &fmu)?;
                input.set_continuous_inputs(time, true, &fmu)?;
            }

            loop {
                let mut newDiscreteStatesNeeded: bool = false;
                let mut terminateSimulation: bool = false;
                let mut _nominalsOfContinuousStatesChanged: bool = false;
                let mut _valuesOfContinuousStatesChanged: bool = false;

                call(fmu.newDiscreteStates(
                    &mut newDiscreteStatesNeeded,
                    &mut terminateSimulation,
                    &mut _nominalsOfContinuousStatesChanged,
                    &mut _valuesOfContinuousStatesChanged,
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

                if !newDiscreteStatesNeeded {
                    break;
                }
            }

            call(fmu.enterContinuousTimeMode())?;

            solver.reset(time)?;
        }
    }

    if let Some(path) = &settings.final_fmu_state_file {
        write_final_fmu_state(&fmu, path)?;
    }

    call(fmu.terminate())?;

    Ok(())
}
