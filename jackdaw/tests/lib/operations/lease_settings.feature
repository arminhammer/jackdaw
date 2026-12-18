@operations @workers @lease-settings
Feature: Lease settings that cannot work are refused
  As an operator running several engines on one store
  I want a lease that could not be kept to be refused when the engine is built
  So that I do not find out when another engine takes a running instance over

  # A lease has to outlast the wait between renewals, and the wait has to be a wait: with a zero poll interval the
  # engine would renew in a tight loop, and with a lease no longer than the wait it would lapse between renewals.
  @implemented
  Scenario Outline: The builder refuses a lease that could not be kept
    Given the engine has a lease of <lease> and looks every <poll>
    When I build the engine with those settings
    Then the build fails with "<message>"

    Examples:
      | lease        | poll         | message                                          |
      | 0 seconds    | 1 second     | the lease needs a duration                       |
      | 30 seconds   | 0 seconds    | the poll interval needs a duration               |
      | 1 second     | 1 second     | the lease has to outlast the poll interval       |
      | 500 milliseconds | 2 seconds | the lease has to outlast the poll interval      |

  @implemented
  Scenario: The builder accepts a lease that outlasts the poll interval
    Given the engine has a lease of 30 seconds and looks every 1 second
    When I build the engine with those settings
    Then the engine builds
