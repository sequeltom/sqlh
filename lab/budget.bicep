// Once, on the group itself: mail to the subscription's owner if the lab costs more in a month
// than several runs would, so a forgotten machine is noticed. It outlives each run.
param start string = utcNow('yyyy-MM-01')

resource budget 'Microsoft.Consumption/budgets@2023-11-01' = {
  name: 'lab'
  properties: {
    category: 'Cost'
    amount: 10
    timeGrain: 'Monthly'
    timePeriod: {
      startDate: start
    }
    notifications: {
      half: {
        enabled: true
        operator: 'GreaterThan'
        threshold: 50
        // By role, so no address is written here.
        contactEmails: []
        contactRoles: ['Owner']
      }
      all: {
        enabled: true
        operator: 'GreaterThan'
        threshold: 100
        contactEmails: []
        contactRoles: ['Owner']
      }
    }
  }
}
