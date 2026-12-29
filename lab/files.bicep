// The way in for the exe and tests, and out for the logs: Run Command carries 4 KB back, and a
// private subnet reaches storage in its region. Reached only with a key or a token of a few
// hours, both made by lab.ps1.
param location string

resource account 'Microsoft.Storage/storageAccounts@2023-05-01' = {
  name: 'sqlhlab${uniqueString(resourceGroup().id)}'
  location: location
  sku: {
    name: 'Standard_LRS'
  }
  kind: 'StorageV2'
  properties: {
    allowBlobPublicAccess: false
    minimumTlsVersion: 'TLS1_2'
    supportsHttpsTrafficOnly: true
  }

  resource blobs 'blobServices' = {
    name: 'default'

    resource container 'containers' = {
      name: 'lab'
    }
  }
}

output account string = account.name
