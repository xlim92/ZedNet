namespace Calculator.NUnit;

using global::NUnit.Framework;

[TestFixture]
public class Tests
{
    [SetUp]
    public void SetUp() { }

    [Test]
    public void Adds() => Assert.That(1 + 1, Is.EqualTo(2));

    [TestCase(1, 2)]
    [TestCase(2, 4)]
    public void Doubles(int value, int expected) { }

    [TestCaseSource(nameof(Cases))]
    public void FromSource(int value) { }

    private static int[] Cases = [1, 2];
}
