using Microsoft.VisualStudio.TestTools.UnitTesting;

namespace Calculator.MSTest
{
    namespace Inner
    {
        [TestClass]
        public class MultiplyTests<T>
        {
            [TestMethod]
            public void Multiplies() { }

            [DataTestMethod]
            [DataRow(2, 3)]
            public void Rows(int a, int b) { }

            [TestInitialize]
            public void Init() { }
        }
    }
}
