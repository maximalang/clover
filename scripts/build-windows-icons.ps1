# Rebuild the Windows EXE, shortcut, tray and HWND icon family. No downloads.
# Keep assets/icon.png untouched: it is the approved original, not an output.
# Windows PowerShell 5.1: powershell -NoProfile -File scripts/build-windows-icons.ps1 [-Check]
[CmdletBinding()]
param([switch]$Check)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\clover-ui\assets')).Path
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;

public static class CloverOpticalIcon {
    // At alpha >= 16 the 256px source mark occupies [20,236) on each axis.
    // Reframe its existing pixels once; leave a real antialiased edge instead
    // of imposing a new silhouette or blowing up a previously reduced frame.
    const double Master = 256.0;
    const double View = 228.0;
    static readonly int[] Sizes = {16,20,24,32,40,48,64,128,256};
    static double Unit(double v) { return Math.Min(1,Math.Max(0,v)); }
    static double Linear(double v) { v/=255; return v<=.04045 ? v/12.92 : Math.Pow((v+.055)/1.055,2.4); }
    static byte Srgb(double v) { v=Unit(v); return Byte(v<=.0031308 ? 12.92*v : 1.055*Math.Pow(v,1/2.4)-.055); }
    static byte Byte(double v) { return (byte)Math.Floor(255*Unit(v)+.5); }
    static double Sinc(double x) { return Math.Abs(x)<1e-10 ? 1 : Math.Sin(Math.PI*x)/(Math.PI*x); }
    struct Tap { public int I; public double W; public Tap(int i,double w){I=i; W=w;} }

    static Tap[][] Kernel(int size, bool horizontal) {
        // Very small registered sizes get subpixel centring, not hand-redrawn artwork.
        double view = size==16 ? 230 : (size==20 ? 226 : View);
        double shift = size==16 ? (horizontal ? .25 : .125) : (size==20 ? .25 : 0);
        double scale=view/size, width=Math.Max(scale,1);
        var all = new Tap[size][];
        for (int x=0;x<size;x++) {
            double pos=(Master-view)/2+(x+.5-shift)*scale-.5, total=0;
            var taps=new List<Tap>();
            for(int i=(int)Math.Ceiling(pos-3*width); i<=Math.Floor(pos+3*width);i++) {
                double d=(i-pos)/width, w=Sinc(d)*Sinc(d/3);
                total+=w;
                if(i>=0 && i<256) taps.Add(new Tap(i,w)); // outside source: transparent
            }
            all[x]=taps.ConvertAll(v=>new Tap(v.I,v.W/total)).ToArray();
        }
        return all;
    }
    static byte[] Frame(double[] master, int n) {
        var tx=Kernel(n,true); var ty=Kernel(n,false); var row=new double[256*n*4]; var outp=new byte[n*n*4];
        for(int y=0;y<256;y++) for(int x=0;x<n;x++) foreach(var t in tx[x]) {
            int m=(y*256+t.I)*4, o=(y*n+x)*4;
            for(int k=0;k<4;k++) row[o+k]+=t.W*master[m+k];
        }
        for(int y=0;y<n;y++) for(int x=0;x<n;x++) {
            int o=(y*n+x)*4; double a=0, r=0, g=0, b=0;
            foreach(var t in ty[y]) { int m=(t.I*n+x)*4; r+=t.W*row[m]; g+=t.W*row[m+1]; b+=t.W*row[m+2]; a+=t.W*row[m+3]; }
            outp[o+3]=Byte(a);
            if(outp[o+3]!=0) {outp[o]=Srgb(r/a); outp[o+1]=Srgb(g/a); outp[o+2]=Srgb(b/a);}
        }
        return outp;
    }
    static byte[] Png(byte[] raw,int n) {
        using(var bm=new Bitmap(n,n,PixelFormat.Format32bppArgb))
        using(var stream=new MemoryStream()) {
            for(int y=0;y<n;y++) for(int x=0;x<n;x++) {
                int i=(y*n+x)*4;bm.SetPixel(x,y,Color.FromArgb(raw[i+3],raw[i],raw[i+1],raw[i+2]));
            }
            bm.Save(stream,ImageFormat.Png);return stream.ToArray();
        }
    }
    static void Output(string path,byte[] buf,bool check) {
        if(!check) { File.WriteAllBytes(path,buf);return; }
        byte[] current=File.ReadAllBytes(path);
        if(current.Length==buf.Length) {
            int k=0;while(k<buf.Length && current[k]==buf[k]) k++;
            if(k==buf.Length)return;
        }
        throw new InvalidDataException("Stale Windows icon output: "+Path.GetFileName(path));
    }
    public static void Build(string root,bool check) {
        var m=new double[256*256*4];
        using(var src=new Bitmap(Path.Combine(root,"icon.png"))) {
            if(src.Width!=256 || src.Height!=256)throw new InvalidDataException("Expected 256x256 approved master");
            for(int y=0;y<256;y++)for(int x=0;x<256;x++){
                var c=src.GetPixel(x,y);int i=(y*256+x)*4;double a=c.A/255.0;
                m[i]=a*Linear(c.R);m[i+1]=a*Linear(c.G);m[i+2]=a*Linear(c.B);m[i+3]=a;
            }
        }
        var pngs=new List<byte[]>();
        foreach(int n in Sizes) {
            var raw=Frame(m,n);pngs.Add(Png(raw,n));
            if(n==64||n==128)Output(Path.Combine(root,"icon"+n+".rgba"),raw,check);
        }
        using(var ms=new MemoryStream())using(var w=new BinaryWriter(ms)) {
            w.Write((ushort)0);w.Write((ushort)1);w.Write((ushort)Sizes.Length);
            int offset=6+16*Sizes.Length;
            for(int i=0;i<Sizes.Length;i++) {
                int n=Sizes[i]; w.Write((byte)(n==256?0:n));w.Write((byte)(n==256?0:n));
                w.Write((byte)0);w.Write((byte)0);w.Write((ushort)1);w.Write((ushort)32);
                w.Write(pngs[i].Length);w.Write(offset);offset+=pngs[i].Length;
            }
            foreach(var bin in pngs)w.Write(bin);w.Flush();
            Output(Path.Combine(root,"icon.ico"),ms.ToArray(),check);
        }
    }
}
'@
[CloverOpticalIcon]::Build($root, [bool]$Check)
