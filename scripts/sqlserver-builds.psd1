# What scripts/install-sqlserver.ps1 installs: for each version its first release's media, its
# current update (the latest cumulative update with its latest security update), and the build
# each leaves (SERVERPROPERTY('ProductVersion'), the registry's PatchLevel). Every file is
# pinned by SHA-256, so a file Microsoft replaces fails the install instead of being used.
#
# To raise an update: find the newest x64 package for the version in the Microsoft Update
# Catalog, copy its download URL (the 40 hex digits in the file's name are its SHA-1), download
# it, check that Microsoft signed it, and set Url, Sha256 and Build here.
# scripts/install-sqlserver.tests.ps1 checks this file's shape.
@{
    '2017' = @{
        MediaFolder = 'https://download.microsoft.com/download/E/F/2/EF23C21D-7860-4F05-88CE-39AA114B014B'
        Media       = @{
            'SQLServer2017-DEV-x64-ENU.exe' = 'd7690a894740ee1464bd42aece860ed4358e83d8af347b60ed1aadfe7c580e05'
            'SQLServer2017-DEV-x64-ENU.box' = '886cdcf0823b6f22fe7608b8f23614119deae1bca9c4d3fe65acee4b4dd8deff'
        }
        Build       = '14.0.1000.169'
        Update      = @{
            # KB5136062, 2026-12
            Url    = 'https://catalog.s.download.windowsupdate.com/c/msdownload/update/software/secu/2026/12/sqlserver2017-kb5136062-x64_2f1a7e54ff00fa4343880702ca5420e473253db3.exe'
            Sha256 = '85dae398069058393387cef10f289945a907d8fd9aea3de618423da0e82fa1f7'
            Build  = '14.0.3580.5'
        }
    }
    '2019' = @{
        MediaFolder = 'https://download.microsoft.com/download/8/4/c/84c6c430-e0f5-476d-bf43-eaaa222a72e0'
        Media       = @{
            'SQLServer2019-DEV-x64-ENU.exe' = '25d4da53ce1d30a03980d7df5685a9627679582b30c7d95780067b9f0fc7ef37'
            'SQLServer2019-DEV-x64-ENU.box' = 'd87aa83f41e4c27938d3989f60aedb07eb526adfe7e5e3153f6a725a44496edf'
        }
        Build       = '15.0.2000.5'
        Update      = @{
            # KB5136060, 2026-12
            Url    = 'https://catalog.s.download.windowsupdate.com/c/msdownload/update/software/secu/2026/12/sqlserver2019-kb5136060-x64_985a4884d8cef85859688d6fe316c3fb3e61cacc.exe'
            Sha256 = '05262eaa5588da89dd72491d9f35065315aa914511a76baa0b903da737c7ed9b'
            Build  = '15.0.4520.7'
        }
    }
    '2022' = @{
        MediaFolder = 'https://download.microsoft.com/download/3/8/d/38de7036-2433-4207-8eae-06e247e17b25'
        Media       = @{
            'SQLServer2022-DEV-x64-ENU.exe' = 'e7ec3372d9f0caa9aab5b58bee8d5fb2725af8ec4a7e43a5094b2104c30a5a00'
            'SQLServer2022-DEV-x64-ENU.box' = '0d79302fb87d32b3f78a6858b44570dbe0098ececda343f1c24d2e87fffff9c0'
        }
        Build       = '16.0.1000.6'
        Update      = @{
            # KB5133578, 2026-12
            Url    = 'https://catalog.s.download.windowsupdate.com/c/msdownload/update/software/secu/2026/12/sqlserver2022-kb5133578-x64_35bc520dfdb2b45afa6ffb30d858b2e0a66fb98d.exe'
            Sha256 = '8eae3ceb86b6c0b949b9a51ef46bb797979a5fdd32eea828e014462be41e6eeb'
            Build  = '16.0.4335.5'
        }
    }
    '2025' = @{
        # Standard Developer has no fixed media URL: Microsoft's small downloader fetches it.
        Downloader  = @{
            Url    = 'https://download.microsoft.com/download/77dc60d3-0139-4dad-83c8-bb52ab22db01/SQL2025-SSEI-StdDev.exe'
            Sha256 = 'f2fdcea621e29b2dd09e3802fd6fe7664a2037bed02349854ccae96c4a03bbf1'
        }
        Media       = @{
            'SQLServer2025-STDDEV-x64-ENU.exe' = '0f9fea4cfbc4d70dd9cc91bbb14151762e54a342c901e4055229b1c3a90257b7'
            'SQLServer2025-STDDEV-x64-ENU.box' = '3a5badac541fa2711ff4725fc41c637f7d10f72ff101ae064644db7507570dcf'
        }
        Build       = '17.0.1000.7'
        Update      = @{
            # KB5133577, 2026-12
            Url    = 'https://catalog.s.download.windowsupdate.com/d/msdownload/update/software/secu/2026/12/sqlserver2025-kb5133577-x64_589acbe8c38edae86d7496bc5184cd2e6dd070c2.exe'
            Sha256 = 'fe3a12b00c302eeae4a6785137b16da0abbbc5730775ff238ae97b4ee1361df6'
            Build  = '17.0.5075.4'
        }
    }
}
