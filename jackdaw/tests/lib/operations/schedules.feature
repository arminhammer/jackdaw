@operations @schedules
Feature: Scheduled workflows
  As a library user
  I want to run workflows on a schedule
  So that recurring jobs are durable too

  Background:
    Given an engine with a Redb store and a controllable clock

  @implemented
  Scenario: A cron schedule starts a workflow at each tick
    Given a schedule "nightly-report" for "ReportWorkflow::run" with cron "0 2 * * *"
    When the clock moves from "2026-01-01T00:00:00Z" to "2026-01-02T03:00:00Z"
    Then "ReportWorkflow" was started twice
    And the instances were started at "2026-01-01T02:00:00Z" and "2026-01-02T02:00:00Z"

  @implemented
  Scenario: An interval schedule starts a workflow at fixed intervals
    Given a schedule for "PollWorkflow::run" every 15 minutes
    When the clock advances 1 hour
    Then "PollWorkflow" was started 4 times

  @implemented
  Scenario Outline: Missed ticks follow the catch-up policy
    Given a schedule with cron "0 * * * *" and catch-up policy "<policy>"
    And the engine was down from "01:30" to "04:30"
    When a new engine starts at "04:30"
    Then <count> instances are started for the missed ticks

    Examples:
      | policy   | count |
      | skip     | 0     |
      | one      | 1     |
      | all      | 3     |

  @implemented
  Scenario: The last fire time is durable
    Given a schedule that fired at "02:00"
    When the engine restarts at "02:10"
    Then the "02:00" tick is not fired again

  @implemented
  Scenario: Overlapping runs follow the overlap policy
    Given a schedule every minute for a workflow that takes 3 minutes
    And the overlap policy is "skip"
    When the clock advances 5 minutes
    Then no two instances of the schedule run at the same time

  @implemented
  Scenario: Scheduled instance ids are deterministic
    Given a schedule "nightly-report"
    When it fires for "2026-01-01T02:00:00Z" on two engines that share a store
    Then one instance "nightly-report/2026-01-01T02:00:00Z" exists

  @implemented @yaml
  Scenario: YAML workflows with a schedule are scheduled by the engine
    Given a YAML workflow with "schedule: { cron: \"0 2 * * *\" }"
    When it is registered on the engine
    Then it is started at each tick like a native schedule

  @implemented
  Scenario: Schedules can be paused, resumed and removed
    Given a running schedule
    When I pause it
    Then no ticks fire until I resume it
    When I remove it
    Then no further ticks fire after a restart

  # A day that no allowed month has can never come, and a schedule that never fires is a mistake that a build
  # should not let through.
  @implemented
  Scenario Outline: A cron expression that can never fire is refused
    When I make a schedule with cron "<cron>"
    Then the schedule is refused with "<message>"

    Examples:
      | cron          | message                                          |
      | 0 0 30 2 *    | no month of `2` has a day of `30`                |
      | 0 0 31 4,6 *  | no month of `4,6` has a day of `31`              |
      | 0 0 32 * *    | invalid cron day-of-month field `32`             |

  @implemented
  Scenario Outline: A cron expression with a day that some month has is accepted
    When I make a schedule with cron "<cron>"
    Then the schedule is accepted

    Examples:
      | cron          |
      | 0 0 29 2 *    |
      | 0 0 31 1,4 *  |
      | 0 0 30 2 1    |
