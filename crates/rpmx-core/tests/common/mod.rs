use std::cell::RefCell;
use std::collections::VecDeque;

use rpmx_core::adapter::{BackendError, CommandOutput, CommandRequest, CommandRunner};

#[allow(dead_code)]
pub struct MockResponse {
    pub expect_program: &'static str,
    pub expect_args_contain: &'static [&'static str],
    pub expect_elevate: Option<bool>,
    pub output: CommandOutput,
}

#[allow(dead_code)]
pub struct StubRunner {
    responses: RefCell<VecDeque<MockResponse>>,
    recorded: RefCell<Vec<CommandRequest>>,
}

#[allow(dead_code)]
impl StubRunner {
    pub fn new(responses: Vec<MockResponse>) -> Self {
        Self {
            responses: RefCell::new(VecDeque::from(responses)),
            recorded: RefCell::new(Vec::new()),
        }
    }

    pub fn calls(&self) -> Vec<CommandRequest> {
        self.recorded.borrow().clone()
    }
}

impl CommandRunner for StubRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, BackendError> {
        self.recorded.borrow_mut().push(req.clone());
        let expected = self
            .responses
            .borrow_mut()
            .pop_front()
            .expect("unexpected command call");
        assert_eq!(req.program, expected.expect_program);
        for arg in expected.expect_args_contain {
            assert!(
                req.args.iter().any(|a| a == arg),
                "expected arg `{arg}` in {:?} for {}",
                req.args,
                req.program
            );
        }
        if let Some(elevate) = expected.expect_elevate {
            assert_eq!(req.elevate, elevate);
        }
        Ok(expected.output)
    }
}

#[allow(dead_code)]
pub fn ok(stdout: &str) -> CommandOutput {
    CommandOutput {
        exit_code: 0,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}
