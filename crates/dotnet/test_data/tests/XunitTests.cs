using System;
using Xunit;

namespace Calculator.Tests
{
    /* [Fact] in a comment is not a test */
    public class CalculatorTests
    {
        private const string Template = @"[Fact] ""quoted"" {";
        private static readonly string Interpolated = $"value: {(true ? "}" : "{")} [Fact]";
        private const char Brace = '{';

        [Fact]
        public void Adds() => Assert.Equal(4, 2 + 2);

        [Theory]
        [InlineData(1, 0)]
        [InlineData(4, 2)]
        public void Divides(int a, int b)
        {
            Assert.Throws<DivideByZeroException>(() => { _ = a / b; });
        }

        [Xunit.FactAttribute(Skip = "not ready")]
        public async Task<int> Generic<T>() where T : class, new()
        {
            var lines = """
                [Fact]
                public void NotATest() {
                """;
            return await Task.FromResult(lines.Length);
        }

        public void Helper() { }

        public class Nested
        {
            [Fact]
            public void Skipped() { }
        }
    }
#if DEBUG
    internal record Point(int X, int Y);
#endif
}

namespace Calculator.Other
{
    public sealed class OtherTests
    {
        [Fact, Trait("Category", "Slow")]
        public void Slow() { }
    }
}
