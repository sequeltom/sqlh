// One scenario's machines (docs/azure-lab.md), in a resource group that is empty between runs.
// lab.ps1 deploys it as a deployment stack, whose removal takes everything here with it.
// Private: no public IP, and a subnet with no way out to the internet.

@description('A key of `scenarios` below.')
@allowed([
  'host2019'
])
param scenario string

@description('When the machines turn themselves off if a run was left behind: UTC, HHmm.')
param shutdownTime string

@description('Made up by Azure for each run and never read: everything goes through Run Command.')
@secure()
param adminPassword string = newGuid()

param size string = 'Standard_D2as_v4'
param location string = resourceGroup().location

// Image versions are pinned, so a rerun is the same machine. One can be withdrawn: raise it
// with `az vm image list -p MicrosoftSQLServer -f <offer> -s <sku> -l eastus2 --all`.
var scenarios = {
  host2019: [
    {
      name: 'host2019'
      image: {
        publisher: 'MicrosoftSQLServer'
        offer: 'sql2019-ws2019'
        sku: 'sqldev-gen2'
        version: '15.0.251107'
      }
    }
  ]
}

module network 'network.bicep' = {
  name: 'network'
  params: {
    location: location
  }
}

module files 'files.bicep' = {
  name: 'files'
  params: {
    location: location
  }
}

module machines 'vm.bicep' = [
  for machine in scenarios[scenario]: {
    name: 'vm-${machine.name}'
    params: {
      name: machine.name
      image: machine.image
      size: size
      subnetId: network.outputs.subnetId
      adminPassword: adminPassword
      shutdownTime: shutdownTime
      location: location
    }
  }
]

output account string = files.outputs.account
