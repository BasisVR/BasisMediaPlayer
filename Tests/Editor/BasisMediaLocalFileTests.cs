using System.IO;
using NUnit.Framework;
using UnityEngine;

public class BasisMediaLocalFileTests
{
    [TestCase("https://content.example.test/a.mp4", false)]
    [TestCase("rtsp://content.example.test/a", false)]
    [TestCase("file:///C:/a.mp4", true)]
    [TestCase("C:\\a.mp4", true)]
    [TestCase("\\\\host\\share\\a.mp4", true)]
    [TestCase("", false)]
    public void LocalFiles(string url, bool local)
    {
        Assert.AreEqual(local, BasisMediaUrlRouter.IsLocalFile(url));
    }

    [TestCase("rtmp://content.example.test/a", false)]
    [TestCase("whep://content.example.test/a", false)]
    [TestCase("ftp://content.example.test/a", true)]
    [TestCase("https:///a", true)]
    [TestCase("clips/a.mp4", true)]
    public void OnlyNetworkAddressesAreNotFiles(string url, bool local)
    {
        Assert.AreEqual(local, BasisMediaUrlRouter.IsLocalFile(url));
    }

    [TestCase("https://content.example.test/a/b.mp4?x=1&y=%2F#t", "https://content.example.test/a/b.mp4?x=1&y=%2F#t")]
    [TestCase("HTTPS://content.example.test/a/../b.mp4", "https://content.example.test/b.mp4")]
    [TestCase("https://content.example.test/a?/../../b", "https://content.example.test/a?/%2E%2E/%2E%2E/b")]
    [TestCase("rtsp://content.example.test:8554/a", "rtsp://content.example.test:8554/a")]
    [TestCase("C:\\clips\\a.mp4", "C:\\clips\\a.mp4")]
    [TestCase("clips/a.mp4", "clips/a.mp4")]
    [TestCase("https:/content.example.test/a", null)]
    [TestCase("https:///a", null)]
    [TestCase("a/b://c", null)]
    [TestCase("ftp://content.example.test/a", null)]
    [TestCase("https://content.example.test/a%7Eb%2Dc%2Ed.mp4?sig=a%2Bb%7E%2d&exp=50%", "https://content.example.test/a%7Eb%2Dc%2Ed.mp4?sig=a%2Bb%7E%2d&exp=50%")]
    [TestCase("https://content.example.test/a|b^c.mp4?p=x|y^z&sig=AbC%3D%3D", "https://content.example.test/a|b^c.mp4?p=x|y^z&sig=AbC%3D%3D")]
    [TestCase("https://content.example.test/a.mp4?next=/x/&sig=q%2F%2f~_.-", "https://content.example.test/a.mp4?next=/x/&sig=q%2F%2f~_.-")]
    [TestCase("https://content.example.test/a/./b..c/...?v=1..2", "https://content.example.test/a/./b..c/...?v=1..2")]
    [TestCase("https://content.example.test/a?u=https://content.example.test/b&sig=1", "https://content.example.test/a?u=https://content.example.test/b&sig=1")]
    [TestCase("https://content.example.test/a/b.mp4?Policy=eyJ_&Signature=ab~cd-ef__&Key-Pair-Id=K1", "https://content.example.test/a/b.mp4?Policy=eyJ_&Signature=ab~cd-ef__&Key-Pair-Id=K1")]
    [TestCase("https://content.example.test/a b.mp4", "https://content.example.test/a b.mp4")]
    [TestCase("HTTPS://Content.Example.test/a", "HTTPS://Content.Example.test/a")]
    [TestCase("rtsp://user:p%40ss@content.example.test:8554/a", "rtsp://user:p%40ss@content.example.test:8554/a")]
    [TestCase("rtsp://user:p@ss@content.example.test/a", null)]
    [TestCase("http://3dprinter/a", "http://3dprinter/a")]
    [TestCase("http://[2001:db8::1]:8080/a?s=%7E", "http://[2001:db8::1]:8080/a?s=%7E")]
    [TestCase("http://1.2.3.4/a%2D", "http://1.2.3.4/a%2D")]
    [TestCase("https://content.example.test/a?r=/../b&s=%7E", "https://content.example.test/a?r=/%2E%2E/b&s=~")]
    [TestCase("http://1.2.3/a%2D", "http://1.2.0.3/a%2D")]
    [TestCase("https://a.1/x", null)]
    [TestCase("https://xn--a.example.test/x", null)]
    [TestCase("https://con%74ent.example.test/a", null)]
    [TestCase("https://[1::2::3]/a", null)]
    [TestCase("https://[::1%25x]/a", null)]
    [TestCase("https://content.example.test:99999/a", null)]
    public void TheEngineGetsTheJudgedAddress(string url, string expected)
    {
        Assert.AreEqual(expected != null, BasisMediaUrlRouter.TryEngineAddress(url, out string address));
        if (expected != null)
        {
            Assert.AreEqual(expected, address);
        }
    }

    [TestCase("http")]
    [TestCase("https")]
    [TestCase("rtsp")]
    [TestCase("rist")]
    public void NoDotSegmentReachesTheEngine(string scheme)
    {
        foreach (string tail in new[] { "/../../a", "/x/..", "/?/../../a", "/#/../../a", "/x?..\\..\\a", "/..\\..\\a", "/x/..?q", "/x/%2e%2E/a", "/x/.%2e", "/?a/%2E./b", "/a\t/../b" })
        {
            Assert.IsTrue(BasisMediaUrlRouter.TryEngineAddress(scheme + "://content.example.test" + tail, out string address), tail);
            foreach (string part in address.Split('/', '\\', '?', '#'))
            {
                Assert.AreNotEqual("..", part, tail);
            }
        }
    }

    [Test]
    public void ACaptureKeepsItsOwnKindOfFile()
    {
        string root = Path.GetFullPath(Application.persistentDataPath);
        Assert.AreEqual(Path.Combine(root, "a.csv"), BasisMediaCapturePath.Resolve("a.csv", "x.csv", out _));
        Assert.AreEqual(Path.Combine(root, "a.json.csv"), BasisMediaCapturePath.Resolve("a.json", "x.csv", out _));
        Assert.AreEqual(Path.Combine(root, "x.csv"), BasisMediaCapturePath.Resolve("", "x.csv", out _));
        Assert.IsNull(BasisMediaCapturePath.Resolve("../a.csv", "x.csv", out _));
        Assert.IsNull(BasisMediaCapturePath.Resolve("a.json:b.csv", "x.csv", out _));
        Assert.IsNull(BasisMediaCapturePath.Resolve(root, "x.csv", out _));
        Assert.IsTrue(BasisMediaPlayerSecurity.TrySandboxScreenshotPath("a.json", out string path, out _));
        Assert.AreEqual(".png", Path.GetExtension(path));
    }
}
