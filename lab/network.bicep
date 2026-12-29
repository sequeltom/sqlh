param location string

// No rules of its own: the default ones let in only the network itself.
resource rules 'Microsoft.Network/networkSecurityGroups@2024-05-01' = {
  name: 'lab'
  location: location
}

resource network 'Microsoft.Network/virtualNetworks@2024-05-01' = {
  name: 'lab'
  location: location
  properties: {
    addressSpace: {
      addressPrefixes: ['10.20.0.0/16']
    }
    subnets: [
      {
        name: 'machines'
        properties: {
          addressPrefix: '10.20.1.0/24'
          networkSecurityGroup: {
            id: rules.id
          }
          // Private. Storage in the same region stays reachable, which is all a run needs.
          defaultOutboundAccess: false
        }
      }
    ]
  }
}

output subnetId string = network.properties.subnets[0].id
