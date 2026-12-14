$ErrorActionPreference = 'Stop'
# WinINet per-connection options preserve the user's manual proxy and bypass list.
Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class ProxyOptions {
    [StructLayout(LayoutKind.Sequential)] struct List {
        public int size; public IntPtr name; public int count, error; public IntPtr items;
    }
    [StructLayout(LayoutKind.Explicit)] struct Value {
        [FieldOffset(0)] public IntPtr text; [FieldOffset(0)] public int number;
        [FieldOffset(0)] public long filetime;
    }
    [StructLayout(LayoutKind.Sequential)] struct Option { public int id; public Value value; }
    [DllImport("wininet.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern bool InternetQueryOptionW(IntPtr h,int option,ref List list,ref int len);
    [DllImport("wininet.dll", SetLastError=true)]
    static extern bool InternetSetOptionW(IntPtr h,int option,ref List list,int len);
    [DllImport("wininet.dll", SetLastError=true, EntryPoint="InternetSetOptionW")]
    static extern bool Notify(IntPtr h,int option,IntPtr data,int len);
    [DllImport("kernel32.dll")] static extern IntPtr GlobalFree(IntPtr ptr);
    public static object[] Read() {return Access(false,0,null);}
    public static void Write(int flags,string url) {Access(true,flags,url);}
    static object[] Access(bool write,int flags,string url) {
        int size=Marshal.SizeOf(typeof(Option));
        IntPtr items=Marshal.AllocHGlobal(2*size);
        IntPtr input=write && url!=null ? Marshal.StringToHGlobalUni(url) : IntPtr.Zero;
        try {
            var a=new Option {id=1,value=new Value {number=flags}};
            var b=new Option {id=4,value=new Value {text=input}};
            Marshal.StructureToPtr(a,items,false);
            Marshal.StructureToPtr(b,IntPtr.Add(items,size),false);
            int length=Marshal.SizeOf(typeof(List));
            var list=new List {size=length,count=2,items=items};
            if(write) {
                if(!InternetSetOptionW(IntPtr.Zero,75,ref list,length)) throw new Win32Exception();
                Notify(IntPtr.Zero,39,IntPtr.Zero,0); Notify(IntPtr.Zero,37,IntPtr.Zero,0);
                return null;
            }
            if(!InternetQueryOptionW(IntPtr.Zero,75,ref list,ref length)) throw new Win32Exception();
            a=(Option)Marshal.PtrToStructure(items,typeof(Option));
            b=(Option)Marshal.PtrToStructure(IntPtr.Add(items,size),typeof(Option));
            try {return new object[]{a.value.number,Marshal.PtrToStringUni(b.value.text)};}
            finally {if(b.value.text!=IntPtr.Zero) GlobalFree(b.value.text);}
        } finally {Marshal.FreeHGlobal(items); if(input!=IntPtr.Zero) Marshal.FreeHGlobal(input);}
    }
}
"@
$url = $env:TINYSHELL_PAC
$before = [ProxyOptions]::Read()
try {
    [ProxyOptions]::Write(5, $url)
    $applied = [ProxyOptions]::Read()
    if ($applied[0] -ne 5 -or $applied[1] -ne $url) { throw 'Proxy settings were rejected' }
    [Console]::WriteLine('READY')
    [void][Console]::In.ReadLine()
} finally {
    $current = [ProxyOptions]::Read()
    if ($current[1] -eq $url) {
        $flags = if ($current[0] -eq 5) { $before[0] } else { $current[0] }
        [ProxyOptions]::Write($flags, $before[1])
        $restored = [ProxyOptions]::Read()
        if ($restored[0] -ne $flags -or [string]$restored[1] -ne [string]$before[1]) {
            throw 'Could not restore original proxy settings'
        }
    }
}
[Console]::WriteLine('DONE')
