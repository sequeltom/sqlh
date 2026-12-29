param name string
param image object
param size string
param subnetId string
@secure()
param adminPassword string
param adminName string = 'labadmin'
param shutdownTime string
param location string

resource nic 'Microsoft.Network/networkInterfaces@2024-05-01' = {
  name: name
  location: location
  properties: {
    ipConfigurations: [
      {
        name: 'ip'
        properties: {
          subnet: {
            id: subnetId
          }
        }
      }
    ]
  }
}

resource machine 'Microsoft.Compute/virtualMachines@2024-07-01' = {
  name: name
  location: location
  properties: {
    hardwareProfile: {
      vmSize: size
    }
    storageProfile: {
      imageReference: image
      osDisk: {
        createOption: 'FromImage'
        // The stack doesn't know the disk: it goes with its machine.
        deleteOption: 'Delete'
        managedDisk: {
          storageAccountType: 'Premium_LRS'
        }
      }
    }
    osProfile: {
      computerName: name
      adminUsername: adminName
      adminPassword: adminPassword
      windowsConfiguration: {
        provisionVMAgent: true
        // No restart in the middle of a test.
        enableAutomaticUpdates: false
      }
    }
    networkProfile: {
      networkInterfaces: [
        {
          id: nic.id
          properties: {
            deleteOption: 'Delete'
          }
        }
      ]
    }
  }
}

// The name is Azure's convention; without it the schedule does nothing.
resource shutdown 'Microsoft.DevTestLab/schedules@2018-09-15' = {
  name: 'shutdown-computevm-${name}'
  location: location
  properties: {
    status: 'Enabled'
    taskType: 'ComputeVmShutdownTask'
    dailyRecurrence: {
      time: shutdownTime
    }
    timeZoneId: 'UTC'
    targetResourceId: machine.id
    notificationSettings: {
      status: 'Disabled'
    }
  }
}
